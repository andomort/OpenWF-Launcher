//! Install or replace the portable runtime.
//!
//! Normal launches use the embedded self-bootstrap policy and never require
//! developer environment variables. `OPENWF_RUNTIME_PACKAGE_URL`, `_SIZE` and
//! `_SHA256` remain an explicit offline/development override that downloads a
//! prebuilt runtime ZIP through the same activation path.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::Url;
use serde::Serialize;
use tauri::State;

use crate::download::{DownloadRequest, download};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::runtime_manifest::{
    invalidate_runtime_verification_cache, verify_runtime, verify_runtime_cached,
};
use crate::runtime_provision::{
    BootstrapStage, RuntimeBootstrapConfig, VerifiedArchive, extract_archive_with_tar,
    load_bootstrap_config, stage_bootstrap_runtime,
};
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};

const ENV_URL: &str = "OPENWF_RUNTIME_PACKAGE_URL";
const ENV_SIZE: &str = "OPENWF_RUNTIME_PACKAGE_SIZE";
const ENV_SHA256: &str = "OPENWF_RUNTIME_PACKAGE_SHA256";
const TRIAL_LABEL: &str = "OpenWF Stage 1 runtime trial 0.1.3";
const RUNTIME_DISK_HEADROOM_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
struct RuntimePackage {
    url: String,
    size_bytes: u64,
    sha256: String,
}

#[derive(Debug, Clone)]
enum RuntimeSelection {
    EnvironmentPackage(RuntimePackage),
    PortableBootstrap(Box<RuntimeBootstrapConfig>),
}

impl RuntimeSelection {
    fn label(&self) -> String {
        match self {
            Self::EnvironmentPackage(_) => TRIAL_LABEL.to_owned(),
            Self::PortableBootstrap(config) => format!(
                "OpenWF portable runtime (Node {} + SpaceNinjaServer {})",
                config.node.version,
                &config.space_ninja_server.commit[..12]
            ),
        }
    }

    fn method(&self) -> &'static str {
        match self {
            Self::EnvironmentPackage(_) => "environmentPackage",
            Self::PortableBootstrap(_) => "portableBootstrap",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSetupStatus {
    pub label: String,
    pub installed: bool,
    pub invalid_existing_runtime: bool,
    /// True when either the explicit environment override or embedded
    /// self-bootstrap policy is available to start setup.
    pub package_configured: bool,
    /// `environmentPackage`, `portableBootstrap`, or `unavailable`.
    pub setup_method: String,
    pub package_size_bytes: Option<u64>,
    pub package_sha256: Option<String>,
    pub runtime_directory: String,
    pub notices_directory: String,
    pub notices_installed: bool,
    pub configuration_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInstallReceipt {
    pub label: String,
    pub source: String,
    pub runtime_directory: String,
    pub tools_directory: String,
    pub notices_directory: String,
    pub verified_archives: Vec<VerifiedArchive>,
    pub manifest_components: usize,
    pub replaced_previous: bool,
    pub previous_runtime_backup: Option<String>,
}

#[derive(Debug)]
struct QuarantinedRuntime {
    /// Original launcher-root path and its temporary sibling rollback path.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl QuarantinedRuntime {
    fn restore(&self) -> Result<(), String> {
        for (original, backup) in self.moved.iter().rev() {
            fs::rename(backup, original).map_err(|error| {
                format!(
                    "restore {} from {}: {error}",
                    original.display(),
                    backup.display()
                )
            })?;
        }
        Ok(())
    }

    fn remove(&self) -> Result<(), String> {
        for (_, backup) in &self.moved {
            let metadata = fs::symlink_metadata(backup).map_err(|error| {
                format!(
                    "inspect temporary runtime rollback {}: {error}",
                    backup.display()
                )
            })?;
            if crate::file_ops::is_forbidden_link_reparse(backup, &metadata) {
                return Err(format!(
                    "refusing to delete reparse-point rollback path {}",
                    backup.display()
                ));
            }
            if metadata.is_dir() {
                fs::remove_dir_all(backup).map_err(|error| {
                    format!(
                        "delete temporary runtime rollback {}: {error}",
                        backup.display()
                    )
                })?;
            } else {
                fs::remove_file(backup).map_err(|error| {
                    format!(
                        "delete temporary runtime rollback file {}: {error}",
                        backup.display()
                    )
                })?;
            }
        }
        Ok(())
    }
}

fn quarantine_existing_runtime(root: &Path) -> Result<QuarantinedRuntime, SessionCommandError> {
    let stamp = chrono::Utc::now().timestamp_millis();
    let layout = LauncherLayout::new(root);
    let candidates = [
        layout.runtime_dir(),
        layout.server_dir(),
        layout.tools_dir(),
        layout.bootstrapper_dir(),
    ];
    let mut moved = Vec::new();
    for original in candidates {
        if !original.exists() {
            continue;
        }
        let Some(name) = original.file_name() else {
            continue;
        };
        // Keep any rollback copy as a temporary sibling of the component it
        // replaces, not in a persistent launcher trash tree.
        let backup = original.with_file_name(format!("{}.old-{stamp}", name.to_string_lossy()));
        if fs::symlink_metadata(&backup).is_ok() {
            for (restore_to, restore_from) in moved.iter().rev() {
                let _ = fs::rename(restore_from, restore_to);
            }
            return Err(SessionCommandError::new(
                "runtime_replace_backup_failed",
                format!(
                    "The temporary runtime rollback path already exists: {}",
                    backup.display()
                ),
                true,
            ));
        }
        if let Err(error) = fs::rename(&original, &backup) {
            for (restore_to, restore_from) in moved.iter().rev() {
                let _ = fs::rename(restore_from, restore_to);
            }
            return Err(SessionCommandError::new(
                "runtime_replace_backup_failed",
                format!(
                    "Could not move the previous {} to its temporary rollback path: {error}",
                    original.display()
                ),
                true,
            ));
        }
        moved.push((original, backup));
    }
    Ok(QuarantinedRuntime { moved })
}

fn configured_package() -> Result<Option<RuntimePackage>, String> {
    let url = std::env::var(ENV_URL)
        .ok()
        .filter(|value| !value.trim().is_empty());
    let size = std::env::var(ENV_SIZE).ok();
    let sha = std::env::var(ENV_SHA256).ok();
    if url.is_none() && size.is_none() && sha.is_none() {
        return Ok(None);
    }
    let url = url.ok_or_else(|| format!("{ENV_URL} is not configured"))?;
    let parsed = Url::parse(&url).map_err(|error| format!("{ENV_URL} is invalid: {error}"))?;
    let loopback_http_trial = cfg!(debug_assertions)
        && parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1");
    if (parsed.scheme() != "https" && !loopback_http_trial) || parsed.host_str().is_none() {
        return Err(format!(
            "{ENV_URL} must be HTTPS (loopback HTTP is allowed only in a debug trial)"
        ));
    }
    let size_text = size.ok_or_else(|| format!("{ENV_SIZE} is not configured"))?;
    let size_bytes = size_text
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("{ENV_SIZE} must be a positive byte count"))?;
    if size_bytes == 0 {
        return Err(format!("{ENV_SIZE} must be positive"));
    }
    let sha256 = sha
        .ok_or_else(|| format!("{ENV_SHA256} is not configured"))?
        .trim()
        .to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{ENV_SHA256} must be a 64-character SHA-256 digest"
        ));
    }
    Ok(Some(RuntimePackage {
        url,
        size_bytes,
        sha256,
    }))
}

fn resolve_selection() -> Result<RuntimeSelection, String> {
    if let Some(package) = configured_package()? {
        return Ok(RuntimeSelection::EnvironmentPackage(package));
    }
    let config = load_bootstrap_config()
        .map_err(|error| format!("The bundled runtime bootstrap policy is unusable: {error}"))?;
    Ok(RuntimeSelection::PortableBootstrap(Box::new(config)))
}

fn runtime_is_valid(root: &Path) -> bool {
    verify_runtime(root).is_ok()
}

fn has_any_runtime_target(root: &Path) -> bool {
    let layout = LauncherLayout::new(root);
    layout.runtime_dir().exists()
        || layout.server_dir().exists()
        || layout.tools_dir().exists()
        || layout.bootstrapper_dir().exists()
}

fn status_for(root: &Path, selection: Result<RuntimeSelection, String>) -> RuntimeSetupStatus {
    let layout = LauncherLayout::new(root);
    let runtime = layout.runtime_dir();
    let installed = verify_runtime_cached(root).is_ok();
    let notices = layout.notices_dir();
    let notices_installed =
        layout.notice_inventory_json().is_file() && layout.notice_inventory_markdown().is_file();
    let (selection, configuration_error) = match selection {
        Ok(selection) => (Some(selection), None),
        Err(error) => (None, Some(error)),
    };
    let package = match &selection {
        Some(RuntimeSelection::EnvironmentPackage(package)) => Some(package.clone()),
        _ => None,
    };
    RuntimeSetupStatus {
        label: selection
            .as_ref()
            .map(RuntimeSelection::label)
            .unwrap_or_else(|| "OpenWF portable runtime".to_owned()),
        installed,
        invalid_existing_runtime: has_any_runtime_target(root) && !installed,
        package_configured: selection.is_some(),
        setup_method: selection
            .as_ref()
            .map(RuntimeSelection::method)
            .unwrap_or("unavailable")
            .to_owned(),
        package_size_bytes: package.as_ref().map(|item| item.size_bytes),
        package_sha256: package.as_ref().map(|item| item.sha256.clone()),
        runtime_directory: runtime.to_string_lossy().into_owned(),
        notices_directory: notices.to_string_lossy().into_owned(),
        notices_installed,
        configuration_error,
    }
}

fn runtime_required_bytes(selection: &RuntimeSelection) -> u64 {
    let downloads = match selection {
        RuntimeSelection::EnvironmentPackage(package) => package.size_bytes,
        RuntimeSelection::PortableBootstrap(config) => config
            .node
            .size_bytes
            .saturating_add(config.space_ninja_server.size_bytes)
            .saturating_add(config.mongo_db.size_bytes),
    };
    // Downloads are retained while extraction, npm installation, and setup
    // tools expand into staging. Reserve twice the pinned download footprint
    // plus explicit headroom for those unpacked files.
    downloads
        .saturating_mul(2)
        .saturating_add(RUNTIME_DISK_HEADROOM_BYTES)
}

fn runtime_space_error(
    root: &Path,
    required_bytes: u64,
    available_bytes: u64,
) -> Option<SessionCommandError> {
    if available_bytes >= required_bytes {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required to set up or reinstall the runtime (downloads, extracted staging, and {} safety headroom), but only {} is available. Free space or choose another launcher folder, then try again.",
        root.display(),
        crate::disk_space::format_gb(required_bytes),
        crate::disk_space::format_gb(RUNTIME_DISK_HEADROOM_BYTES),
        crate::disk_space::format_gb(available_bytes),
    );
    let shortfall = crate::disk_space::DiskSpaceShortfall::new(
        root,
        Some(required_bytes),
        Some(available_bytes),
        None,
        message.clone(),
    );
    let mut error = SessionCommandError::new("insufficient_disk_space", message, true);
    error.detail = Some(shortfall.requirement_summary());
    Some(error)
}

async fn ensure_runtime_disk_space(
    root: &Path,
    selection: &RuntimeSelection,
) -> Result<(), SessionCommandError> {
    let required = runtime_required_bytes(selection);
    let directory = root.to_path_buf();
    let available =
        tokio::task::spawn_blocking(move || crate::disk_space::available_bytes(&directory))
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "runtime_disk_space_check_failed",
                    format!(
                        "The free disk-space check for runtime setup stopped unexpectedly: {error}"
                    ),
                    true,
                )
            })?
            .map_err(|error| {
                SessionCommandError::new(
                    "runtime_disk_space_check_failed",
                    format!(
                        "OpenWF could not check free disk space in {}: {error}",
                        root.display()
                    ),
                    true,
                )
            })?;
    if let Some(error) = runtime_space_error(root, required, available) {
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
pub async fn get_runtime_setup_status(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<RuntimeSetupStatus, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || status_for(&root, resolve_selection()))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "runtime_status_worker_failed",
                format!("The runtime status check stopped unexpectedly: {error}"),
                true,
            )
        })
}

fn receipt(
    label: &str,
    source: &str,
    root: &Path,
    archives: Vec<VerifiedArchive>,
    manifest_components: usize,
    replaced_previous: bool,
) -> RuntimeInstallReceipt {
    let layout = LauncherLayout::new(root);
    RuntimeInstallReceipt {
        label: label.to_owned(),
        source: source.to_owned(),
        runtime_directory: layout.runtime_dir().to_string_lossy().into_owned(),
        tools_directory: layout.tools_dir().to_string_lossy().into_owned(),
        notices_directory: layout.notices_dir().to_string_lossy().into_owned(),
        verified_archives: archives,
        manifest_components,
        replaced_previous,
        // Rollback copies are temporary and are deleted immediately after the
        // new runtime is verified; no persistent backup path is retained.
        previous_runtime_backup: None,
    }
}

fn activate_staged_runtime(
    root: &Path,
    stage: BootstrapStage,
    replace: bool,
    replace_invalid: bool,
    handle: &JobHandle,
) -> Result<(usize, Option<QuarantinedRuntime>), SessionCommandError> {
    handle.update(
        "verifying_runtime",
        "Verifying pinned runtime components before activation",
        None,
        None,
    );
    let layout = LauncherLayout::new(root);
    let manifest = verify_runtime(&stage.root).map_err(|error| {
        SessionCommandError::new(
            "runtime_package_invalid",
            format!("The staged runtime did not pass its sealed manifest: {error}"),
            false,
        )
    })?;
    if !stage.runtime.is_dir()
        || !stage.server.is_dir()
        || !stage.tools.is_dir()
        || !stage.bootstrapper.is_dir()
        || !stage.notices.join("notice-inventory.json").is_file()
        || !stage.notices.join("NOTICE-INVENTORY.md").is_file()
    {
        return Err(SessionCommandError::new(
            "runtime_package_invalid",
            "The staged runtime is missing server, setup tools, Bootstrapper files, or its third-party notice inventory.",
            false,
        ));
    }
    let target_runtime = layout.runtime_dir();
    let target_server = layout.server_dir();
    let target_tools = layout.tools_dir();
    let target_bootstrapper = layout.bootstrapper_dir();
    if replace_invalid && !replace {
        return Err(SessionCommandError::new(
            "runtime_target_exists",
            "Explicit replacement of a damaged runtime requires an existing runtime folder.",
            false,
        ));
    }
    if replace_invalid && !has_any_runtime_target(root) {
        return Err(SessionCommandError::new(
            "runtime_target_changed",
            "The damaged runtime disappeared during staging; nothing was replaced.",
            false,
        ));
    }
    if replace && !replace_invalid && !runtime_is_valid(root) {
        return Err(SessionCommandError::new(
            "runtime_target_changed",
            "The existing runtime changed or became invalid during staging; it was not replaced.",
            false,
        ));
    }
    if !replace && has_any_runtime_target(root) {
        return Err(SessionCommandError::new(
            "runtime_target_exists",
            "Runtime, server, tools, or Bootstrapper files appeared during staging; nothing was overwritten.",
            false,
        ));
    }
    for parent in [layout.launcher_dir(), layout.core_dir()] {
        fs::create_dir_all(&parent).map_err(|error| {
            SessionCommandError::new(
                "runtime_activate_failed",
                format!("Could not create {}: {error}", parent.display()),
                true,
            )
        })?;
    }
    // The new tree has passed staging verification. Only now move the old
    // runtime, SpaceNinjaServer, tools and Bootstrapper directories to
    // temporary sibling rollback paths. OpenWF-Core\ServerData,
    // OpenWF-Core\Services, Games, Mods, and Launcher\cache are untouched.
    invalidate_runtime_verification_cache();
    let previous = if replace {
        handle.update(
            "backing_up_runtime",
            "Moving the previous runtime, SpaceNinjaServer, tools, and Bootstrapper to temporary rollback paths",
            None,
            None,
        );
        Some(quarantine_existing_runtime(root)?)
    } else {
        None
    };
    let previous_server = previous.as_ref().and_then(|previous| {
        previous
            .moved
            .iter()
            .find(|(original, _)| original == &target_server)
            .map(|(_, backup)| backup.clone())
    });
    let components: [(&str, &Path, &Path); 4] = [
        ("runtime", &stage.runtime, &target_runtime),
        ("SpaceNinjaServer", &stage.server, &target_server),
        ("setup tools", &stage.tools, &target_tools),
        ("Bootstrapper", &stage.bootstrapper, &target_bootstrapper),
    ];
    let mut activated: Vec<(&Path, &Path)> = Vec::new();
    let mut stripped_assets_move_started = false;
    let activation: Result<(), SessionCommandError> = (|| {
        for (label, staged, target) in components {
            if let Err(error) = fs::rename(staged, target) {
                for (activated_staged, activated_target) in activated.iter().rev() {
                    let _ = fs::rename(activated_target, activated_staged);
                }
                return Err(SessionCommandError::new(
                    "runtime_activate_failed",
                    format!("Could not activate {label}: {error}"),
                    true,
                ));
            }
            activated.push((staged, target));
        }
        if let Some(previous_server) = previous_server.as_deref() {
            crate::server_updates::preserve_cert(previous_server, &target_server).map_err(
                |error| {
                    SessionCommandError::new(
                        "runtime_activation_preserve_failed",
                        format!("Could not preserve SpaceNinjaServer certificates: {error}"),
                        true,
                    )
                },
            )?;
            stripped_assets_move_started = true;
            crate::server_updates::move_stripped_assets(previous_server, &target_server).map_err(
                |error| {
                    SessionCommandError::new(
                        "runtime_activation_preserve_failed",
                        format!("Could not preserve SpaceNinjaServer stripped assets: {error}"),
                        true,
                    )
                },
            )?;
        }
        verify_runtime(root).map_err(|error| {
            SessionCommandError::new(
                "runtime_activation_invalid",
                format!("Activated runtime failed verification: {error}"),
                false,
            )
        })?;
        Ok(())
    })();
    if let Err(error) = activation {
        if stripped_assets_move_started
            && target_server.exists()
            && let Some(previous_server) = previous_server.as_deref()
            && let Err(restore_error) =
                crate::server_updates::move_stripped_assets(&target_server, previous_server)
        {
            invalidate_runtime_verification_cache();
            return Err(SessionCommandError::new(
                "runtime_restore_failed",
                format!(
                    "{}; returning the previous SpaceNinjaServer stripped assets also failed: {restore_error}. Previous components remain at these temporary rollback paths: {}.",
                    error.message,
                    previous
                        .as_ref()
                        .map(|previous| {
                            previous
                                .moved
                                .iter()
                                .map(|(_, backup)| backup.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .unwrap_or_default()
                ),
                false,
            ));
        }
        for (staged, target) in activated.iter().rev() {
            if target.exists() {
                let _ = fs::rename(target, staged);
            }
        }
        if let Some(previous) = &previous
            && let Err(restore_error) = previous.restore()
        {
            invalidate_runtime_verification_cache();
            return Err(SessionCommandError::new(
                "runtime_restore_failed",
                format!(
                    "{}; restoring the previous runtime also failed: {restore_error}. Previous components remain at these temporary rollback paths: {}.",
                    error.message,
                    previous
                        .moved
                        .iter()
                        .map(|(_, backup)| backup.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                false,
            ));
        }
        invalidate_runtime_verification_cache();
        return Err(error);
    }
    invalidate_runtime_verification_cache();
    if let Some(previous) = &previous
        && let Err(error) = previous.remove()
    {
        crate::launcher_log::record_process(
            "WARN",
            "runtime.rollback_cleanup_failed",
            &[("error", error.as_str())],
        );
    }
    handle.update("committing", "Runtime verified and active", None, None);
    let _ = fs::remove_dir_all(&stage.root);
    let _ = layout.cleanup_empty_work();
    Ok((manifest.components.len(), None))
}

async fn install_bootstrap_runtime(
    root: &Path,
    _config: &RuntimeBootstrapConfig,
    label: &str,
    handle: &JobHandle,
    replace: bool,
    replace_invalid: bool,
) -> Result<RuntimeInstallReceipt, SessionCommandError> {
    let stage = stage_bootstrap_runtime(root, handle).await?;
    let archives = stage.archives.clone();
    let (components, _) = activate_staged_runtime(root, stage, replace, replace_invalid, handle)?;
    Ok(receipt(
        label,
        "portableBootstrap",
        root,
        archives,
        components,
        replace,
    ))
}

async fn install_runtime_package(
    root: &Path,
    package: &RuntimePackage,
    label: &str,
    handle: &JobHandle,
    replace: bool,
    replace_invalid: bool,
) -> Result<RuntimeInstallReceipt, SessionCommandError> {
    let layout = LauncherLayout::new(root);
    let archive = layout
        .runtime_download_cache_dir()
        .join(format!("{}.zip", package.sha256));
    let cancel = handle.cancel_flag();
    handle.update(
        "acquiring_runtime",
        "Downloading or validating the pinned runtime package",
        Some(0),
        Some(package.size_bytes),
    );
    let summary = download(
        &DownloadRequest {
            url: package.url.clone(),
            destination: archive.clone(),
            expected_size: Some(package.size_bytes),
            expected_sha256: Some(package.sha256.clone()),
        },
        Some(&cancel),
        |progress| {
            handle.update(
                "acquiring_runtime",
                "Downloading or validating the pinned runtime package",
                Some(progress.bytes_done),
                progress.bytes_total,
            );
        },
    )
    .await
    .map_err(|error| {
        if error.is_cancelled() {
            SessionCommandError::new(
                "runtime_setup_cancelled",
                "Runtime setup was cancelled.",
                true,
            )
        } else {
            SessionCommandError::new(
                "runtime_download_failed",
                format!("The pinned runtime package could not be acquired: {error}"),
                error.retryable,
            )
        }
    })?;
    if cancel.is_requested() {
        return Err(SessionCommandError::new(
            "runtime_setup_cancelled",
            "Runtime setup was cancelled.",
            true,
        ));
    }
    handle.update(
        "extracting_runtime",
        "Extracting the verified runtime package",
        None,
        None,
    );
    let work = layout.work_runtime_dir();
    if work.exists() {
        fs::remove_dir_all(&work).map_err(|error| {
            SessionCommandError::new(
                "runtime_extract_failed",
                format!("Could not clear the previous incomplete runtime staging folder: {error}"),
                true,
            )
        })?;
    }
    fs::create_dir_all(&work).map_err(|error| {
        SessionCommandError::new(
            "runtime_extract_failed",
            format!("Could not create the runtime extraction directory: {error}"),
            true,
        )
    })?;
    let log_path = layout.bootstrap_log_file();
    extract_archive_with_tar(
        &archive,
        &work,
        &cancel,
        "extracting the pinned runtime package",
        &log_path,
    )
    .await?;
    if cancel.is_requested() {
        return Err(SessionCommandError::new(
            "runtime_setup_cancelled",
            "Runtime setup was cancelled before activation.",
            true,
        ));
    }
    let stage_layout = LauncherLayout::new(&work);
    let unpacked_runtime = stage_layout.runtime_dir();
    let unpacked_server = stage_layout.server_dir();
    let unpacked_tools = stage_layout.tools_dir();
    let unpacked_bootstrapper = stage_layout.bootstrapper_dir();
    let unpacked_notices = stage_layout.notices_dir();
    verify_runtime(&work).map_err(|error| {
        SessionCommandError::new(
            "runtime_package_invalid",
            format!("The extracted runtime did not pass its pinned manifest: {error}"),
            false,
        )
    })?;
    if !unpacked_tools.join("7z").join("7z.exe").is_file()
        || !unpacked_tools
            .join("sideloadify")
            .join("sideloadify-cli.exe")
            .is_file()
        || !unpacked_server.join("src").join("index.ts").is_file()
        || !unpacked_bootstrapper.join("dwmapi.dll").is_file()
    {
        return Err(SessionCommandError::new(
            "runtime_package_invalid",
            "The runtime package is missing expected setup tools, SpaceNinjaServer, or Bootstrapper files.",
            false,
        ));
    }
    if !unpacked_notices.join("notice-inventory.json").is_file()
        || !unpacked_notices.join("NOTICE-INVENTORY.md").is_file()
    {
        return Err(SessionCommandError::new(
            "runtime_package_invalid",
            "The runtime package does not contain its required third-party notice inventory.",
            false,
        ));
    }
    let stage = BootstrapStage {
        root: work,
        runtime: unpacked_runtime,
        server: unpacked_server,
        tools: unpacked_tools,
        bootstrapper: unpacked_bootstrapper,
        notices: unpacked_notices,
        archives: vec![VerifiedArchive {
            component: "runtimePackage".to_owned(),
            url: summary.url,
            bytes: summary.bytes,
            sha256: summary.sha256,
        }],
    };
    let archives = stage.archives.clone();
    let (components, _) = activate_staged_runtime(root, stage, replace, replace_invalid, handle)?;
    Ok(receipt(
        label,
        "environmentPackage",
        root,
        archives,
        components,
        replace,
    ))
}

#[tauri::command]
pub async fn start_runtime_setup(
    replace_invalid: Option<bool>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, SessionCommandError> {
    start_runtime_setup_with(
        paths.inner(),
        jobs.inner(),
        sessions.inner(),
        replace_invalid.unwrap_or(false),
    )
    .await
}

async fn start_runtime_setup_with(
    paths: &Arc<AppPaths>,
    jobs: &Arc<JobManager>,
    sessions: &Arc<SessionManager>,
    replace_invalid: bool,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "setting up the runtime")?;
    let selection = match resolve_selection() {
        Ok(selection) => selection,
        Err(error) => {
            return Err(SessionCommandError::new(
                "runtime_policy_invalid",
                format!("Runtime setup is not available: {error}"),
                false,
            ));
        }
    };
    let root_for_checks = paths.root();
    ensure_runtime_disk_space(&root_for_checks, &selection).await?;
    let label = selection.label();
    let job_label = match &selection {
        RuntimeSelection::EnvironmentPackage(_) => "trial-0.1.3".to_owned(),
        RuntimeSelection::PortableBootstrap(config) => {
            format!("portable-{}", config.node.version)
        }
    };
    let Some(job) = jobs.try_create_exclusive("runtime", &job_label, None, true) else {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Another preparation, installation, or runtime setup is already running.",
            false,
        ));
    };
    // Reap a normally exited game before considering runtime occupancy, even
    // when no runtime is currently installed and the replacement branch below
    // would not be entered.
    sessions.reap_exited_game().await;
    let replace = has_any_runtime_target(&root_for_checks);
    if replace {
        if !runtime_is_valid(&root_for_checks) && !replace_invalid {
            jobs.rollback_create(&job);
            return Err(SessionCommandError::new(
                "runtime_target_exists",
                "The existing runtime is not manifest-valid; confirm Reinstall runtime to replace the damaged copy.",
                false,
            ));
        }
        if sessions.is_occupied().await {
            jobs.rollback_create(&job);
            return Err(SessionCommandError::new(
                "runtime_session_active",
                "Stop the current OpenWF session before replacing its runtime. Player data in OpenWF-Core\\ServerData is not part of runtime replacement.",
                false,
            ));
        }
    }
    let handle = job.clone();
    let root = paths.root();
    tauri::async_runtime::spawn(async move {
        handle.update("starting", "Starting verified runtime setup", None, None);
        let result = match &selection {
            RuntimeSelection::EnvironmentPackage(package) => {
                install_runtime_package(&root, package, &label, &handle, replace, replace_invalid)
                    .await
            }
            RuntimeSelection::PortableBootstrap(config) => {
                install_bootstrap_runtime(&root, config, &label, &handle, replace, replace_invalid)
                    .await
            }
        };
        let _ = LauncherLayout::new(&root).cleanup_empty_work();
        match result {
            Ok(receipt) => {
                let replaced = receipt.replaced_previous;
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                handle.succeed(
                    result,
                    if replaced {
                        "Portable runtime replaced; previous runtime copy deleted"
                    } else {
                        "Portable runtime verified and installed"
                    },
                );
            }
            Err(error) if handle.is_cancelled() || error.code == "runtime_setup_cancelled" => {
                handle.cancelled();
            }
            Err(error) => handle.fail(JobError {
                code: error.code,
                message: error.message,
                detail: error.detail,
                retryable: error.retryable,
            }),
        }
    });
    Ok(job.view())
}

#[cfg(test)]
mod tests {
    use super::{
        BootstrapStage, RUNTIME_DISK_HEADROOM_BYTES, RuntimeSelection, activate_staged_runtime,
        configured_package, quarantine_existing_runtime, runtime_is_valid, runtime_required_bytes,
        runtime_space_error, stage_bootstrap_runtime,
    };
    use crate::jobs::JobManager;
    use crate::runtime_manifest::verify_runtime;
    use crate::runtime_provision::{load_bootstrap_config, write_runtime_manifest};
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn write_runtime(stage_root: &std::path::Path, marker: &str) {
        let config = load_bootstrap_config().unwrap();
        for (relative, bytes) in [
            ("Launcher/runtime/node/node.exe", format!("node-{marker}")),
            (
                "OpenWF-Core/SpaceNinjaServer/src/index.ts",
                format!("entry-{marker}"),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/package-lock.json",
                "lock".to_owned(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/config.json",
                "config".to_owned(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/node_modules/.cache/mongod-x64-win32-7.0.34.exe",
                format!("mongo-{marker}"),
            ),
            (
                "Launcher/runtime/acquisition/worker/src/run-mango.js",
                format!("worker-{marker}"),
            ),
            (
                "Launcher/runtime/acquisition/worker/node_modules/steam-manifest-tools/package.json",
                "{\"version\":\"0.1.14\"}".to_owned(),
            ),
        ] {
            let path = stage_root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        write_runtime_manifest(stage_root, &config).unwrap();
    }

    fn stage(root: &std::path::Path, marker: &str) -> BootstrapStage {
        let base = crate::layout::LauncherLayout::new(root).work_runtime_dir();
        let layout = crate::layout::LauncherLayout::new(&base);
        let runtime = layout.runtime_dir();
        let server = layout.server_dir();
        let tools = layout.tools_dir();
        let bootstrapper = layout.bootstrapper_dir();
        let notices = layout.notices_dir();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&server).unwrap();
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(&bootstrapper).unwrap();
        fs::create_dir_all(&notices).unwrap();
        write_runtime(&base, marker);
        fs::create_dir_all(tools.join("7z")).unwrap();
        fs::write(bootstrapper.join("dwmapi.dll"), format!("dll-{marker}")).unwrap();
        fs::write(tools.join("7z").join("7z.exe"), format!("tool-{marker}")).unwrap();
        fs::write(notices.join("notice-inventory.json"), "{}").unwrap();
        fs::write(notices.join("NOTICE-INVENTORY.md"), "# notices").unwrap();
        BootstrapStage {
            root: base,
            runtime,
            server,
            tools,
            bootstrapper,
            notices,
            archives: Vec::new(),
        }
    }

    #[test]
    fn runtime_package_environment_overrides_are_optional_for_normal_launches() {
        // Unit tests do not set the override variables. The default is the
        // embedded self-bootstrap path, not a misconfigured trial package.
        assert!(configured_package().is_ok());
        assert!(load_bootstrap_config().is_ok());
        let temp = tempdir().unwrap();
        let status = super::status_for(temp.path(), super::resolve_selection());
        assert!(status.package_configured);
        assert_eq!(status.setup_method, "portableBootstrap");
        assert!(status.configuration_error.is_none());
        assert!(status.label.contains("26.15.1"));
    }

    #[test]
    fn quarantine_restore_returns_every_previous_component_to_its_original_path() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        for (relative, content) in [
            ("Launcher/runtime/old-runtime", "runtime"),
            ("Launcher/tools/old-tools", "tools"),
            ("OpenWF-Core/Bootstrapper/dwmapi.dll", "dll"),
            ("OpenWF-Core/SpaceNinjaServer/old-server", "server"),
            ("OpenWF-Core/ServerData/database/keep", "profile"),
            ("OpenWF-Core/Services/keep", "service"),
            ("Games/41.0.7/game.bin", "game"),
            ("Mods/keep", "mod"),
            ("Launcher/cache/bases/keep", "cache"),
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
        }
        let backup = quarantine_existing_runtime(root).unwrap();
        assert!(!layout.runtime_dir().exists());
        assert!(!layout.tools_dir().exists());
        assert!(!layout.bootstrapper_dir().exists());
        assert!(!layout.server_dir().exists());
        assert!(layout.server_data_dir().join("database/keep").is_file());
        assert!(layout.services_dir().join("keep").is_file());
        assert!(layout.games_dir().join("41.0.7/game.bin").is_file());
        assert!(layout.mods_dir().join("keep").is_file());
        assert!(layout.cache_dir().join("bases/keep").is_file());
        backup.restore().unwrap();
        assert_eq!(
            fs::read_to_string(layout.runtime_dir().join("old-runtime")).unwrap(),
            "runtime"
        );
        assert_eq!(
            fs::read_to_string(layout.tools_dir().join("old-tools")).unwrap(),
            "tools"
        );
        assert_eq!(
            fs::read_to_string(layout.server_dir().join("old-server")).unwrap(),
            "server"
        );
        assert_eq!(
            fs::read_to_string(layout.bootstrapper_dll()).unwrap(),
            "dll"
        );
    }

    #[test]
    fn replacement_activates_new_runtime_and_preserves_game_player_and_cache_data() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        write_runtime(root, "old");
        fs::create_dir_all(layout.tools_dir().join("7z")).unwrap();
        fs::write(layout.tools_dir().join("7z/7z.exe"), "old-tool").unwrap();
        fs::create_dir_all(layout.bootstrapper_dir()).unwrap();
        fs::write(layout.bootstrapper_dll(), "old-dll").unwrap();
        fs::create_dir_all(layout.notices_dir()).unwrap();
        fs::write(layout.notice_inventory_json(), "old").unwrap();
        fs::write(layout.notice_inventory_markdown(), "old").unwrap();
        for (relative, content) in [
            (
                "OpenWF-Core/ServerData/database/profile.wt",
                "player profile",
            ),
            ("OpenWF-Core/ServerData/config.json", "{}"),
            ("OpenWF-Core/Services/keep.bin", "services"),
            ("Games/41.0.7/Warframe.x64.exe", "game files"),
            ("Mods/library.json", "{}"),
            (
                "Launcher/cache/bases/230411-3355344869077358827/Warframe.x64.exe",
                "base",
            ),
            ("Launcher/cache/patches/44.1.4.1.7z", "patch"),
            ("Launcher/cache/runtime-download/partial.bin", "partial"),
            ("Launcher/cache/npm/package.tgz", "npm cache"),
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let staged = stage(root, "new");
        let manager = JobManager::new();
        let job = manager.create("runtime", "portable-26.15.1");
        let (components, previous) =
            activate_staged_runtime(root, staged, true, false, &job).unwrap();
        assert_eq!(components, 7);
        assert!(previous.is_none());
        let mut top_level: Vec<String> = fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        top_level.sort();
        assert_eq!(top_level, ["Games", "Launcher", "Mods", "OpenWF-Core"]);
        for directory in [layout.launcher_dir(), layout.core_dir()] {
            assert!(
                fs::read_dir(directory)
                    .unwrap()
                    .flatten()
                    .all(|entry| !entry.file_name().to_string_lossy().contains(".old-")),
                "temporary rollback must be deleted"
            );
        }
        assert!(
            !layout.work_dir().exists(),
            "empty work tree must be removed"
        );
        assert!(runtime_is_valid(root));
        assert_eq!(verify_runtime(root).unwrap().components.len(), 7);
        assert_eq!(fs::read_to_string(layout.node_exe()).unwrap(), "node-new");
        assert_eq!(
            fs::read_to_string(layout.tools_dir().join("7z/7z.exe")).unwrap(),
            "tool-new"
        );
        assert_eq!(
            fs::read_to_string(layout.bootstrapper_dll()).unwrap(),
            "dll-new"
        );
        assert_eq!(
            fs::read_to_string(layout.server_data_dir().join("database/profile.wt")).unwrap(),
            "player profile"
        );
        assert_eq!(
            fs::read_to_string(layout.game_dir("41.0.7").join("Warframe.x64.exe")).unwrap(),
            "game files"
        );
        assert_eq!(
            fs::read_to_string(
                layout
                    .cache_dir()
                    .join("bases/230411-3355344869077358827/Warframe.x64.exe")
            )
            .unwrap(),
            "base"
        );
        assert!(layout.cache_dir().join("patches/44.1.4.1.7z").is_file());
        assert!(
            layout
                .cache_dir()
                .join("runtime-download/partial.bin")
                .is_file()
        );
        assert!(layout.cache_dir().join("npm/package.tgz").is_file());
        assert!(layout.services_dir().join("keep.bin").is_file());
        assert!(layout.mods_dir().join("library.json").is_file());
    }

    #[test]
    fn replacement_preserves_chat_tls_certificates_and_stripped_assets() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        write_runtime(root, "old");
        let old_cert = layout.server_dir().join("cert");
        fs::create_dir_all(&old_cert).unwrap();
        fs::write(old_cert.join("cert.pem"), b"chat tls certificate").unwrap();
        fs::write(old_cert.join("key.pem"), b"chat tls private key").unwrap();
        let old_assets = layout.stripped_assets_dir().join("0");
        fs::create_dir_all(&old_assets).unwrap();
        fs::write(old_assets.join("blob.bin"), b"stripped asset bytes").unwrap();

        let staged = stage(root, "new");
        let manager = JobManager::new();
        let job = manager.create("runtime", "portable-26.15.1");
        activate_staged_runtime(root, staged, true, false, &job).unwrap();

        assert_eq!(
            fs::read(layout.server_dir().join("cert/cert.pem")).unwrap(),
            b"chat tls certificate"
        );
        assert_eq!(
            fs::read(layout.server_dir().join("cert/key.pem")).unwrap(),
            b"chat tls private key"
        );
        assert_eq!(
            fs::read(layout.stripped_assets_dir().join("0/blob.bin")).unwrap(),
            b"stripped asset bytes"
        );
        assert_eq!(fs::read_to_string(layout.node_exe()).unwrap(), "node-new");
        assert!(
            fs::read_dir(layout.core_dir())
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().contains(".old-")),
            "temporary rollback server tree must be removed after preserving both add-ons"
        );
    }

    #[test]
    fn partial_runtime_targets_are_reported_invalid_and_replaceable() {
        for (label, relative) in [
            ("server", "OpenWF-Core/SpaceNinjaServer"),
            ("tools", "Launcher/tools"),
            ("bootstrapper", "OpenWF-Core/Bootstrapper"),
        ] {
            let temp = tempdir().unwrap();
            let root = temp.path();
            let layout = crate::layout::LauncherLayout::new(root);
            let partial = root.join(relative);
            fs::create_dir_all(&partial).unwrap();
            fs::write(partial.join("old-marker"), label).unwrap();
            assert!(!layout.runtime_dir().exists(), "{label}");
            assert!(super::has_any_runtime_target(root), "{label}");

            let status = super::status_for(root, super::resolve_selection());
            assert!(!status.installed, "{label}");
            assert!(status.invalid_existing_runtime, "{label}");

            let staged = stage(root, label);
            let manager = JobManager::new();
            let job = manager.create("runtime", "portable-26.15.1");
            let (components, previous) = activate_staged_runtime(root, staged, true, true, &job)
                .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(components, 7, "{label}");
            assert!(previous.is_none(), "{label}");
            assert!(runtime_is_valid(root), "{label}");
            assert!(!partial.join("old-marker").exists(), "{label}");
            assert!(layout.node_exe().is_file(), "{label}");
            assert!(layout.tools_dir().join("7z/7z.exe").is_file(), "{label}");
            assert!(layout.bootstrapper_dll().is_file(), "{label}");
            assert!(!layout.work_dir().exists(), "{label}");
            for directory in [layout.launcher_dir(), layout.core_dir()] {
                assert!(
                    fs::read_dir(directory)
                        .unwrap()
                        .flatten()
                        .all(|entry| { !entry.file_name().to_string_lossy().contains(".old-") }),
                    "{label}: temporary rollback must be deleted"
                );
            }
            let status = super::status_for(root, super::resolve_selection());
            assert!(status.installed, "{label}");
            assert!(!status.invalid_existing_runtime, "{label}");
        }
    }

    #[test]
    fn invalid_staging_is_rejected_before_the_previous_runtime_is_quarantined() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        write_runtime(root, "old");
        fs::create_dir_all(layout.tools_dir()).unwrap();
        fs::write(layout.tools_dir().join("keep"), "old-tools").unwrap();
        fs::create_dir_all(layout.notices_dir()).unwrap();
        fs::write(layout.notice_inventory_json(), "old").unwrap();
        let staged = stage(root, "broken");
        let staged_root = staged.root.clone();
        fs::write(
            crate::layout::LauncherLayout::new(&staged.root).runtime_manifest_file(),
            b"broken",
        )
        .unwrap();
        let manager = JobManager::new();
        let job = manager.create("runtime", "portable-26.15.1");
        let error = activate_staged_runtime(root, staged, true, false, &job).unwrap_err();
        assert_eq!(error.code, "runtime_package_invalid");
        assert!(runtime_is_valid(root));
        assert_eq!(fs::read_to_string(layout.node_exe()).unwrap(), "node-old");
        assert_eq!(
            fs::read_to_string(layout.tools_dir().join("keep")).unwrap(),
            "old-tools"
        );
        assert!(!root.join("trash").exists());
        let _ = fs::remove_dir_all(&staged_root);
    }

    #[tokio::test]
    #[ignore = "downloads pinned upstream Node, tools, SNS dependencies and MongoDB; set OPENWF_M4_LIVE_TRIAL_ROOT"]
    async fn live_portable_bootstrap_downloads_verifies_and_activates() {
        let root = PathBuf::from(
            std::env::var_os("OPENWF_M4_LIVE_TRIAL_ROOT")
                .expect("set OPENWF_M4_LIVE_TRIAL_ROOT to a new absolute trial folder"),
        );
        assert!(root.is_absolute());
        let layout = crate::layout::LauncherLayout::new(&root);
        assert!(
            !layout.runtime_dir().exists(),
            "live trial requires a root without an activated runtime"
        );
        fs::create_dir_all(&root).unwrap();
        let manager = JobManager::new();
        let job = manager.create("runtime", "portable-26.15.1");
        let stage = stage_bootstrap_runtime(&root, &job)
            .await
            .expect("self-bootstrap stages from real upstream artifacts");
        assert_eq!(stage.archives.len(), 7);
        assert!(stage.runtime.join("node/node.exe").is_file());
        assert!(
            stage
                .runtime
                .join("acquisition/worker/node_modules/steam-manifest-tools/package.json")
                .is_file()
        );
        assert!(
            stage
                .server
                .join("node_modules/.cache/mongod-x64-win32-7.0.34.exe")
                .is_file()
        );
        let (components, previous) = activate_staged_runtime(&root, stage, false, false, &job)
            .expect("verified staged runtime activates atomically");
        assert_eq!(components, 7);
        assert!(previous.is_none());
        assert!(runtime_is_valid(&root));
        assert!(layout.tools_dir().join("7z/7z.exe").is_file());
        assert!(layout.tools_dir().join("7z/7z.dll").is_file());
        assert!(
            layout
                .runtime_download_cache_dir()
                .join("7zr.exe")
                .is_file()
        );
        assert!(!layout.tools_dir().join("7z/7zr.exe").exists());
        assert!(
            layout
                .tools_dir()
                .join("wimlib/unpacked/wimlib-imagex.exe")
                .is_file()
        );
        assert!(layout.notice_inventory_json().is_file());
        assert!(layout.notice_inventory_markdown().is_file());
    }

    #[tokio::test]
    async fn runtime_setup_refuses_a_root_that_still_needs_first_run_setup() {
        let temp = tempdir().unwrap();
        let paths = std::sync::Arc::new(crate::session_service::AppPaths::new(
            temp.path().to_path_buf(),
            true,
        ));
        let jobs = std::sync::Arc::new(JobManager::new());
        let sessions = std::sync::Arc::new(crate::session_service::SessionManager::new());
        let error = super::start_runtime_setup_with(&paths, &jobs, &sessions, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, "runtime_not_ready");
        assert!(!jobs.has_active());
        assert!(
            !crate::layout::LauncherLayout::new(temp.path())
                .runtime_dir()
                .exists()
        );
    }

    #[test]
    fn confirmed_reinstall_replaces_a_damaged_runtime_and_deletes_the_temporary_rollback() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        write_runtime(root, "old");
        let damaged = layout.runtime_dir();
        fs::write(layout.node_exe(), b"quarantined-corruption").unwrap();
        fs::write(damaged.join("keep-for-rollback.txt"), b"old tree").unwrap();
        assert!(!runtime_is_valid(root));
        let staged = stage(root, "new");
        let manager = JobManager::new();
        let job = manager.create("runtime", "portable-26.15.1");
        let refused = activate_staged_runtime(root, staged.clone(), true, false, &job).unwrap_err();
        assert_eq!(refused.code, "runtime_target_changed");
        assert!(damaged.join("keep-for-rollback.txt").is_file());

        let (components, previous) =
            activate_staged_runtime(root, staged, true, true, &job).unwrap();
        assert_eq!(components, 7);
        assert!(previous.is_none());
        assert!(runtime_is_valid(root));
        assert_eq!(fs::read_to_string(layout.node_exe()).unwrap(), "node-new");
        assert!(!damaged.join("keep-for-rollback.txt").exists());
        for directory in [layout.launcher_dir(), layout.core_dir()] {
            assert!(
                fs::read_dir(directory)
                    .unwrap()
                    .flatten()
                    .all(|entry| { !entry.file_name().to_string_lossy().contains(".old-") })
            );
        }
        assert!(!layout.work_dir().exists());
    }

    #[test]
    fn runtime_preflight_includes_staging_headroom_and_returns_structured_space_error() {
        let config = load_bootstrap_config().unwrap();
        let selection = RuntimeSelection::PortableBootstrap(Box::new(config));
        let required = runtime_required_bytes(&selection);
        assert!(
            required
                > RUNTIME_DISK_HEADROOM_BYTES
                    + super::load_bootstrap_config().unwrap().node.size_bytes
        );
        let root = std::path::Path::new(r"C:\OpenWFTest");
        assert!(runtime_space_error(root, required, required).is_none());
        let error = runtime_space_error(root, required, required - 1)
            .expect("one byte short must fail preflight");
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        let detail = error.detail.as_deref().unwrap();
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains(r"root=C:\OpenWFTest"));
        assert!(error.message.contains("Not enough free disk space"));
    }
}
