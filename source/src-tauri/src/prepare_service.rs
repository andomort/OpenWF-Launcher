//! Launcher orchestration for catalog-derived update-patch installation plans.
//!
//! Catalog rows supply the target and artifact source. General format handlers
//! inspect and extract the payload and derive executable pins at runtime, while
//! one bundled version-independent toolchain policy supplies setup-tool
//! provenance. Runtime materialization stays delegated to the narrow worker
//! and the HTTPS downloaders.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::base_cache::{
    GAME_EXECUTABLE, is_reusable_base, relative_base_directory, write_completion,
};
use crate::cancel::CancelFlag;
use crate::catalog_service::CatalogService;
use crate::disk_space::DiskSpaceShortfall;
use crate::download::{DownloadRequest, download};
use crate::generic_install::{
    DerivedExecutablePins, ExecutionError, PatchMethod, RuntimePatchResolution, RuntimePatchSpec,
    RuntimeSteamResolution, RuntimeSteamSpec, derive_directory_executable_pins,
    derive_executable_pins_from_file, extract_directory_payload, extract_outer_wim_container,
    extract_wim_payload, inspect_wim_container_listing, list_outer_wim_archive,
    resolve_runtime_patch, resolve_runtime_steam,
};
use crate::install_service::{
    INSTALL_PLAN_SCHEMA_VERSION, InstallPlan, PayloadExtractor, sha256_file, write_install_plan,
};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::legacy_fixes::PlannedLegacyFix;
use crate::log_rotation::RotatingLog;
use crate::mango_service::{
    ChunkPruneOutcome, MangoError, MangoProgress, MangoProgressPhase, SteamBaseRequest,
    acquire_steam_base_controlled, prune_raw_chunks_after_base_completion,
};
use crate::session_service::{AppPaths, SessionManager, ensure_configured};
use crate::toolchain::{DownloadPolicy, ToolchainPolicy, load_toolchain_policy};
use crate::wimlib_tool::ensure_wimlib;

const PREPARE_SAFETY_HEADROOM_BYTES: u64 = crate::install_service::INSTALL_SAFETY_HEADROOM_BYTES;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeSummary {
    pub catalog_id: String,
    pub version: String,
    pub kind: openwf_core::catalog::CatalogKind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareReceipt {
    pub catalog_id: String,
    pub version: String,
    pub plan_file: String,
    pub base_directory: String,
    pub base_reused: bool,
    pub archive_sha256: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

impl PrepareError {
    fn new(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            detail: None,
            retryable,
        }
    }
}

fn cache_path(root: &Path, relative: &str) -> Result<PathBuf, PrepareError> {
    LauncherLayout::new(root)
        .resolve_cache_relative(relative)
        .map_err(|_| {
            PrepareError::new(
                "prepare_path_invalid",
                "A cache path would leave the launcher cache folder.",
                false,
            )
        })
}

fn root_path(root: &Path, relative: &str) -> Result<PathBuf, PrepareError> {
    LauncherLayout::new(root)
        .resolve_root_relative(relative)
        .map_err(|message| PrepareError::new("prepare_path_invalid", message, false))
}

fn prepare_patch_inspection_bytes(archive_bytes: u64, method: &PatchMethod) -> u64 {
    match method {
        PatchMethod::Directory7z => archive_bytes,
        PatchMethod::Wim7z => archive_bytes.saturating_mul(2),
    }
}

fn prepare_patch_required_bytes(
    remaining_download_bytes: u64,
    archive_bytes: u64,
    method: &PatchMethod,
) -> u64 {
    remaining_download_bytes
        .saturating_add(prepare_patch_inspection_bytes(archive_bytes, method))
        .saturating_add(PREPARE_SAFETY_HEADROOM_BYTES)
}

fn prepare_patch_space_error(
    root: &Path,
    version: &str,
    required_bytes: u64,
    available_bytes: u64,
) -> Option<PrepareError> {
    if available_bytes >= required_bytes {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required to download and inspect the {} patch archive (download, temporary extraction or WIM container overhead, plus {} safety headroom), but only {} is available. Already-downloaded archives and base files were not changed.",
        root.display(),
        crate::disk_space::format_gb(required_bytes),
        version,
        crate::disk_space::format_gb(PREPARE_SAFETY_HEADROOM_BYTES),
        crate::disk_space::format_gb(available_bytes),
    );
    let shortfall = DiskSpaceShortfall::new(
        root,
        Some(required_bytes),
        Some(available_bytes),
        None,
        message.clone(),
    );
    Some(PrepareError {
        code: "insufficient_disk_space".to_owned(),
        message,
        detail: Some(shortfall.requirement_summary()),
        retryable: true,
    })
}

fn ensure_prepare_patch_disk_space(
    root: &Path,
    version: &str,
    remaining_download_bytes: u64,
    archive_bytes: u64,
    method: &PatchMethod,
) -> Result<(), PrepareError> {
    let required = prepare_patch_required_bytes(remaining_download_bytes, archive_bytes, method);
    let available = crate::disk_space::available_bytes(root).map_err(|error| {
        PrepareError::new(
            "prepare_disk_space_check_failed",
            format!(
                "OpenWF could not check free disk space in {} before preparing the {version} patch: {error}",
                root.display()
            ),
            true,
        )
    })?;
    if let Some(error) = prepare_patch_space_error(root, version, required, available) {
        return Err(error);
    }
    Ok(())
}

fn ensure_verified_seven_zip(
    root: &Path,
    toolchain: &crate::toolchain::ToolchainPolicy,
) -> Result<PathBuf, PrepareError> {
    let seven_zip = root_path(root, &toolchain.seven_zip_executable)?;
    if !seven_zip.is_file() {
        return Err(PrepareError::new(
            "seven_zip_missing",
            "A compatible 7-Zip executable is not available at the configured cache tool path.",
            false,
        ));
    }
    crate::toolchain::verify_seven_zip_tool(&seven_zip).map_err(|message| {
        PrepareError::new(
            "seven_zip_integrity_failed",
            format!("The maintained 7-Zip handler failed integrity verification: {message}"),
            false,
        )
    })?;
    Ok(seven_zip)
}

fn ensure_not_cancelled(cancel: Option<&CancelFlag>) -> Result<(), PrepareError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(PrepareError::new(
            "prepare_cancelled",
            "Preparation was cancelled.",
            true,
        ));
    }
    Ok(())
}

fn prepare_error_from_mango(error: MangoError) -> PrepareError {
    match error {
        MangoError::Cancelled => {
            PrepareError::new("prepare_cancelled", "Preparation was cancelled.", true)
        }
        MangoError::InsufficientDiskSpace(shortfall) => PrepareError {
            code: "insufficient_disk_space".to_owned(),
            message: shortfall.message().to_owned(),
            detail: shortfall.detail.clone(),
            retryable: true,
        },
        MangoError::Exit {
            status,
            stderr_tail,
        } => PrepareError {
            code: "base_acquisition_failed".to_owned(),
            message: format!(
                "Official Mango could not finish the base acquisition: Mango worker failed with {status}"
            ),
            detail: (!stderr_tail.is_empty()).then_some(stderr_tail),
            retryable: true,
        },
        MangoError::NativeUnpack(message) => PrepareError {
            code: "base_unpack_failed".to_owned(),
            message: format!("The verified base game could not be unpacked: {message}"),
            detail: Some(message),
            retryable: true,
        },
        other => PrepareError::new(
            "base_acquisition_failed",
            format!("Official Mango could not finish the base acquisition: {other}"),
            true,
        ),
    }
}

fn note_base_cleanup(log_file: &Path, line: &str) {
    if let Ok(mut log) = RotatingLog::open(log_file) {
        let _ = log.write_line(line);
    }
}

/// Update-patch preparation must materialize or reuse the Steam base before
/// starting the patch download. Pause is cooperative between the two phases:
/// confirmed base bytes and cached chunks stay usable for the resumed run.
async fn acquire_base_then_patch<TBase, TPatch, FutBase, FutPatch>(
    cancel: Option<&CancelFlag>,
    acquire_base: impl FnOnce() -> FutBase,
    acquire_patch: impl FnOnce() -> FutPatch,
) -> Result<(TBase, TPatch), PrepareError>
where
    FutBase: Future<Output = Result<TBase, PrepareError>>,
    FutPatch: Future<Output = Result<TPatch, PrepareError>>,
{
    ensure_not_cancelled(cancel)?;
    let base = acquire_base().await?;
    ensure_not_cancelled(cancel)?;
    let patch = acquire_patch().await?;
    ensure_not_cancelled(cancel)?;
    Ok((base, patch))
}

#[tauri::command]
pub fn list_acquisition_recipes(catalog: State<'_, Arc<CatalogService>>) -> Vec<RecipeSummary> {
    let mut recipes = Vec::new();
    for entry in catalog.current_view().entries {
        let available = match entry.kind {
            openwf_core::catalog::CatalogKind::UpdatePatch => {
                matches!(
                    resolve_runtime_patch(&entry),
                    RuntimePatchResolution::Planned(_)
                )
            }
            openwf_core::catalog::CatalogKind::SteamRelease => {
                matches!(
                    resolve_runtime_steam(&entry),
                    RuntimeSteamResolution::Planned(_)
                )
            }
            _ => false,
        };
        if available {
            recipes.push(RecipeSummary {
                catalog_id: entry.stable_id,
                version: entry.version_text,
                kind: entry.kind,
            });
        }
    }
    recipes
}

enum ResolvedPreparation {
    UpdatePatch(RuntimePatchSpec),
    SteamRelease(RuntimeSteamSpec),
}

#[tauri::command]
pub async fn start_prepare(
    catalog_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    catalog: State<'_, Arc<CatalogService>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, PrepareError> {
    start_prepare_with(
        catalog_id,
        paths.inner(),
        jobs.inner(),
        catalog.inner(),
        sessions.inner(),
    )
    .await
}

async fn start_prepare_with(
    catalog_id: String,
    paths: &Arc<AppPaths>,
    jobs: &Arc<JobManager>,
    catalog: &Arc<CatalogService>,
    sessions: &Arc<SessionManager>,
) -> Result<JobView, PrepareError> {
    if let Err(error) = ensure_configured(paths.as_ref(), "preparing a build") {
        return Err(PrepareError::new(
            &error.code,
            error.message,
            error.retryable,
        ));
    }
    let entry = catalog
        .current_view()
        .entries
        .into_iter()
        .find(|entry| entry.stable_id == catalog_id)
        .ok_or_else(|| {
            PrepareError::new(
                "prepare_recipe_not_found",
                "No installer method is available for that build.",
                false,
            )
        })?;
    let preparation = match entry.kind {
        openwf_core::catalog::CatalogKind::UpdatePatch => match resolve_runtime_patch(&entry) {
            RuntimePatchResolution::Planned(spec) => ResolvedPreparation::UpdatePatch(spec),
            RuntimePatchResolution::Unsupported { detail, .. } => {
                return Err(PrepareError::new(
                    "prepare_recipe_not_found",
                    if detail.is_empty() {
                        "The catalog row does not contain enough installation information."
                    } else {
                        detail.as_str()
                    },
                    false,
                ));
            }
        },
        openwf_core::catalog::CatalogKind::SteamRelease => match resolve_runtime_steam(&entry) {
            RuntimeSteamResolution::Planned(spec) => ResolvedPreparation::SteamRelease(spec),
            RuntimeSteamResolution::Unsupported { detail, .. } => {
                return Err(PrepareError::new(
                    "prepare_recipe_not_found",
                    if detail.is_empty() {
                        "The catalog row does not contain enough installation information."
                    } else {
                        detail.as_str()
                    },
                    false,
                ));
            }
        },
        _ => {
            return Err(PrepareError::new(
                "prepare_recipe_not_found",
                "No installer method is available for that build.",
                false,
            ));
        }
    };
    let Some(job) =
        jobs.try_create_exclusive("prepare", &entry.version_text, Some(&catalog_id), true)
    else {
        return Err(PrepareError::new(
            "jobs_busy",
            "Another preparation or installation is already running. Wait for it to finish or cancel it first.",
            false,
        ));
    };
    sessions.reap_exited_game().await;
    if sessions.is_occupied().await {
        jobs.rollback_create(&job);
        return Err(PrepareError::new(
            "prepare_session_active",
            "Stop the current OpenWF session before preparing a build.",
            false,
        ));
    }
    let handle = job.clone();
    let root = paths.root();
    tauri::async_runtime::spawn(async move {
        handle.update(
            "starting",
            "Starting verified cache preparation",
            None,
            None,
        );
        let outcome = match preparation {
            ResolvedPreparation::UpdatePatch(spec) => {
                prepare_generic_directory(&root, spec, Some(&handle)).await
            }
            ResolvedPreparation::SteamRelease(spec) => {
                prepare_steam_release(&root, spec, Some(&handle)).await
            }
        };
        match outcome {
            Ok(receipt) => {
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                handle.succeed(result, "Verified cache ready");
            }
            Err(error) if handle.is_cancelled() || error.code == "prepare_cancelled" => {
                handle.finish_interrupted();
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

async fn acquire_setup_tool(
    root: &Path,
    label: &str,
    tool: &DownloadPolicy,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<(), PrepareError> {
    if let Some(handle) = job {
        handle.update(
            "acquiring_tools",
            format!("Validating or downloading {label}"),
            None,
            Some(tool.size_bytes),
        );
    }
    download(
        &DownloadRequest {
            url: tool.url.clone(),
            destination: root_path(root, &tool.destination)?,
            expected_size: Some(tool.size_bytes),
            expected_sha256: Some(tool.sha256.clone()),
        },
        cancel,
        |progress| {
            if let Some(handle) = job {
                handle.update(
                    "acquiring_tools",
                    format!("Validating or downloading {label}"),
                    Some(progress.bytes_done),
                    progress.bytes_total,
                );
            }
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| {
        if error.is_cancelled() {
            PrepareError::new("prepare_cancelled", "Preparation was cancelled.", true)
        } else {
            PrepareError::new(
                "tool_acquisition_failed",
                format!("A pinned setup tool could not be acquired: {error}"),
                error.retryable,
            )
        }
    })
}

struct PreparedBootstrapper {
    source_relative: String,
    sha256: String,
    #[allow(dead_code)] // Recorded for symmetry with install/import verification.
    size_bytes: u64,
}

fn remove_mismatched_cached_bootstrapper(path: &Path) -> Result<(), PrepareError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file()
                || crate::file_ops::is_forbidden_link_reparse(path, &metadata)
            {
                return Err(PrepareError::new(
                    "bootstrapper_cache_invalid",
                    format!(
                        "The cached Bootstrapper path is not a regular file: {}",
                        path.display()
                    ),
                    false,
                ));
            }
            fs::remove_file(path).map_err(|error| {
                PrepareError::new(
                    "bootstrapper_cache_invalid",
                    format!(
                        "Could not remove the mismatched cached Bootstrapper {}: {error}",
                        path.display()
                    ),
                    true,
                )
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(PrepareError::new(
                "bootstrapper_cache_invalid",
                format!(
                    "Could not inspect the cached Bootstrapper {}: {error}",
                    path.display()
                ),
                true,
            ));
        }
    }
    Ok(())
}

/// Prefer the cached DLL matching the active update state. Only when neither
/// the active state nor the bundled seed verifies is the mismatched cache file
/// removed and the bundled seed downloaded fresh.
async fn acquire_active_bootstrapper(
    root: &Path,
    toolchain: &ToolchainPolicy,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<PreparedBootstrapper, PrepareError> {
    if let Ok(resolved) = crate::bootstrapper_updates::resolve_cached_bootstrapper(root, toolchain)
    {
        return Ok(PreparedBootstrapper {
            source_relative: toolchain.bootstrapper.destination.clone(),
            sha256: resolved.sha256,
            size_bytes: resolved.size_bytes,
        });
    }
    let destination = root_path(root, &toolchain.bootstrapper.destination)?;
    remove_mismatched_cached_bootstrapper(&destination)?;
    acquire_setup_tool(
        root,
        "Bootstrapper DLL",
        &toolchain.bootstrapper,
        job,
        cancel,
    )
    .await?;
    Ok(PreparedBootstrapper {
        source_relative: toolchain.bootstrapper.destination.clone(),
        sha256: toolchain.bootstrapper.sha256.to_ascii_lowercase(),
        size_bytes: toolchain.bootstrapper.size_bytes,
    })
}

/// Materialize only the pinned file fixes for this exact registry row. Missing
/// manual Tools input fails before any Steam base acquisition starts.
async fn acquire_legacy_fixes(
    root: &Path,
    catalog_id: &str,
    version: &str,
    toolchain: &ToolchainPolicy,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<Vec<PlannedLegacyFix>, PrepareError> {
    crate::legacy_fixes::validate_catalog_version(catalog_id, version)
        .map_err(|message| PrepareError::new("legacy_fixes_invalid", message, false))?;
    let archives = crate::legacy_fixes::supplemental_archives(catalog_id)
        .map_err(|error| PrepareError::new("legacy_fixes_invalid", error, false))?;
    let mut planned = Vec::with_capacity(archives.len() + 1);
    for archive in archives {
        ensure_not_cancelled(cancel)?;
        let destination = cache_path(root, &archive.cache_file)?;
        if let Some(handle) = job {
            handle.update(
                "acquiring_fixes",
                format!("Downloading built-in fix: {}", archive.label),
                None,
                Some(archive.size_bytes),
            );
        }
        let label = archive.label.clone();
        let artifact = download(
            &DownloadRequest {
                url: archive.url.clone(),
                destination,
                expected_size: Some(archive.size_bytes),
                expected_sha256: Some(archive.sha256.clone()),
            },
            cancel,
            |progress| {
                if let Some(handle) = job {
                    handle.update(
                        "acquiring_fixes",
                        format!("Downloading built-in fix: {label}"),
                        Some(progress.bytes_done),
                        progress.bytes_total,
                    );
                }
            },
        )
        .await
        .map_err(|error| {
            if error.is_cancelled() {
                PrepareError::new("prepare_cancelled", "Preparation was cancelled.", true)
            } else {
                PrepareError::new(error.code, error.message, error.retryable)
            }
        })?;
        if !artifact.sha256.eq_ignore_ascii_case(&archive.sha256) {
            return Err(PrepareError::new(
                "legacy_fix_digest_mismatch",
                format!(
                    "The {} download did not match its pinned SHA-256.",
                    archive.label
                ),
                true,
            ));
        }
        planned.push(PlannedLegacyFix {
            id: archive.id.clone(),
            sha256: archive.sha256.clone(),
            archive_source: Some(archive.cache_file.clone()),
            tree_source: None,
            size_bytes: Some(archive.size_bytes),
            destination: archive.destination.clone(),
        });
    }
    if crate::legacy_fixes::requires_tools_bundle(catalog_id, version)
        .map_err(|error| PrepareError::new("legacy_fixes_invalid", error, false))?
        && !crate::legacy_fixes::tools_bundle_is_supplied(root)
    {
        ensure_tools_bundle_from_mega(root, toolchain, job, cancel).await?;
    }
    if let Some(tools) = crate::legacy_fixes::tools_bundle_input(root, catalog_id, version)
        .map_err(|error| PrepareError::new("legacy_fixes_invalid", error, false))?
    {
        planned.push(tools);
    }
    Ok(planned)
}

/// Acquire the shared historical Tools bundle once from its pinned public
/// Mega link. The verified archive is inspected as a 7z listing and extracted
/// into the canonical cache, where all eleven compatible builds reuse it.
async fn ensure_tools_bundle_from_mega(
    root: &Path,
    toolchain: &ToolchainPolicy,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<(), PrepareError> {
    let (mega_url, expected_sha1) = crate::legacy_fixes::tools_bundle_mega_source()
        .map_err(|error| PrepareError::new("legacy_fixes_invalid", error, false))?;
    let seven_zip = ensure_verified_seven_zip(root, toolchain)?;
    ensure_not_cancelled(cancel)?;
    let stamp = chrono::Utc::now().timestamp_millis();
    let temporary = LauncherLayout::new(root)
        .fixes_cache_dir()
        .join(format!(".tools-mega-{stamp}-{}.7z", std::process::id()));
    if let Some(handle) = job {
        handle.update(
            "acquiring_tools",
            "Downloading and verifying the 2015.10.21.12.48 Tools bundle from Mega",
            None,
            None,
        );
    }
    let summary = crate::mega_download::download_public_file(
        mega_url,
        &temporary,
        expected_sha1,
        cancel,
        |done, total| {
            if let Some(handle) = job {
                handle.update(
                    "acquiring_tools",
                    "Downloading and verifying the 2015.10.21.12.48 Tools bundle from Mega",
                    Some(done),
                    Some(total),
                );
            }
        },
    )
    .await
    .map_err(|error| {
        if error.is_cancelled() {
            PrepareError::new("prepare_cancelled", "Preparation was cancelled.", true)
        } else {
            PrepareError::new(error.code, error.message, error.retryable)
        }
    })?;
    if cancel.is_some_and(CancelFlag::is_requested) {
        let _ = fs::remove_file(&temporary);
        return Err(PrepareError::new(
            "prepare_cancelled",
            "Preparation was cancelled.",
            true,
        ));
    }
    if let Some(handle) = job {
        handle.update(
            "extracting_tools",
            "Inspecting and extracting the verified Tools bundle",
            None,
            None,
        );
    }
    let extraction_root = root.to_path_buf();
    let extraction_archive = summary.path;
    let extraction_result = tokio::task::spawn_blocking(move || {
        crate::legacy_fixes::activate_downloaded_tools_archive(
            &extraction_root,
            &extraction_archive,
            &seven_zip,
        )
    })
    .await;
    let _ = fs::remove_file(&temporary);
    match extraction_result {
        Ok(Ok(_receipt)) => Ok(()),
        Ok(Err(message)) => Err(PrepareError::new(
            "tools_bundle_extraction_failed",
            format!("The verified Tools bundle could not be activated: {message}"),
            true,
        )),
        Err(error) => Err(PrepareError::new(
            "tools_bundle_extraction_failed",
            format!("The Tools bundle extraction worker stopped unexpectedly: {error}"),
            true,
        )),
    }
}

struct InspectedPayload {
    pins: DerivedExecutablePins,
    cached_wim_sha256: Option<String>,
}

fn remove_inspection_scratch(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn normalized_comparable_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_owned();
    }
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_ascii_lowercase()
}

/// Conservatively decides whether another plan may own a just-cached WIM.
/// Unreadable plan locations count as a reference so rollback never removes
/// shared installation input it cannot inspect.
fn valid_plan_references_cached_wim(root: &Path, destination: &Path) -> bool {
    let layout = LauncherLayout::new(root);
    let plans = layout.plans_dir();
    let metadata = match fs::symlink_metadata(&plans) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if crate::file_ops::is_forbidden_link_reparse(&plans, &metadata) || !metadata.is_dir() {
        return true;
    }
    let entries = match fs::read_dir(&plans) {
        Ok(entries) => entries,
        Err(_) => return true,
    };
    let target = normalized_comparable_path(destination);
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return true,
        };
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
            return true;
        }
        if !metadata.is_file()
            || !path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(plan) = serde_json::from_slice::<InstallPlan>(&bytes) else {
            continue;
        };
        let Some(relative) = plan.cached_wim_container.as_deref() else {
            continue;
        };
        let Ok(referenced) = layout.resolve_cache_relative(relative) else {
            continue;
        };
        if normalized_comparable_path(&referenced) == target {
            return true;
        }
    }
    false
}

fn cleanup_unreferenced_prepared_wim(root: &Path, destination: &Path) {
    if valid_plan_references_cached_wim(root, destination) {
        return;
    }
    let metadata = match fs::symlink_metadata(destination) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "prepare.cached_wim_cleanup_failed",
                &[
                    ("path", destination.to_string_lossy().as_ref()),
                    ("error", detail.as_str()),
                ],
            );
            return;
        }
    };
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(destination, &metadata)
    {
        return;
    }
    if let Err(error) = fs::remove_file(destination) {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "prepare.cached_wim_cleanup_failed",
            &[
                ("path", destination.to_string_lossy().as_ref()),
                ("error", detail.as_str()),
            ],
        );
    }
}

struct PreparedWimCleanupGuard {
    root: PathBuf,
    destination: Option<PathBuf>,
    armed: bool,
}

impl PreparedWimCleanupGuard {
    fn new(root: &Path, destination: Option<PathBuf>) -> Self {
        let armed = destination.is_some();
        Self {
            root: root.to_path_buf(),
            destination,
            armed,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreparedWimCleanupGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(destination) = self.destination.as_deref()
        {
            cleanup_unreferenced_prepared_wim(&self.root, destination);
        }
    }
}

#[allow(clippy::too_many_arguments)] // Explicit inputs keep blocking probe code auditable.
fn inspect_generic_payload(
    seven_zip: &Path,
    archive: &Path,
    spec: &RuntimePatchSpec,
    sideloadify: Option<&Path>,
    inspection: &Path,
    payload: &Path,
    scratch_executable: &Path,
    wimlib: Option<&Path>,
    wim_cache_destination: Option<&Path>,
) -> Result<InspectedPayload, ExecutionError> {
    match spec.method {
        PatchMethod::Directory7z => {
            extract_directory_payload(seven_zip, archive, spec, payload)?;
        }
        PatchMethod::Wim7z => {
            let container = inspection.join("wim-container");
            let listing = list_outer_wim_archive(seven_zip, archive)?;
            let expected_member = inspect_wim_container_listing(&listing)?;
            let wim =
                extract_outer_wim_container(seven_zip, archive, &expected_member, &container)?;
            let wimlib = wimlib.ok_or_else(|| ExecutionError {
                code: "wimlibMissing",
                message: "The verified WIM handler path is unavailable.".to_owned(),
            })?;
            extract_wim_payload(wimlib, &wim, spec, payload)?;
            let pins =
                derive_directory_executable_pins(payload, spec, sideloadify, scratch_executable)?;
            let cached_sha256 = sha256_file(&wim).map_err(|error| ExecutionError {
                code: "wimCacheFailed",
                message: format!("Could not hash the extracted WIM container: {error}"),
            })?;
            let destination = wim_cache_destination.ok_or_else(|| ExecutionError {
                code: "wimCacheFailed",
                message: "No cache destination was supplied for the WIM container.".to_owned(),
            })?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| ExecutionError {
                    code: "wimCacheFailed",
                    message: format!("Could not create the WIM cache directory: {error}"),
                })?;
            }
            if destination.exists() {
                fs::remove_file(destination).map_err(|error| ExecutionError {
                    code: "wimCacheFailed",
                    message: format!("Could not replace the cached WIM container: {error}"),
                })?;
            }
            fs::rename(&wim, destination).map_err(|error| ExecutionError {
                code: "wimCacheFailed",
                message: format!("Could not retain the extracted WIM for installation: {error}"),
            })?;
            return Ok(InspectedPayload {
                pins,
                cached_wim_sha256: Some(cached_sha256),
            });
        }
    }
    let pins = derive_directory_executable_pins(payload, spec, sideloadify, scratch_executable)?;
    Ok(InspectedPayload {
        pins,
        cached_wim_sha256: None,
    })
}

struct UpdatePatchPlanInput<'a> {
    base_directory: &'a str,
    artifact_sha256: &'a str,
    derived: &'a DerivedExecutablePins,
    toolchain: &'a ToolchainPolicy,
    bootstrapper_source: &'a str,
    bootstrapper_sha256: &'a str,
    payload_extractor: PayloadExtractor,
    wimlib_executable: Option<String>,
    wimlib_sha256: Option<String>,
    cached_wim_container: Option<String>,
    cached_wim_sha256: Option<String>,
}

fn build_update_patch_plan(
    spec: &RuntimePatchSpec,
    input: UpdatePatchPlanInput<'_>,
) -> InstallPlan {
    let (sideloadify_executable, sideloadify_sha256) = if spec.sideload_required {
        (
            Some(input.toolchain.sideloadify.destination.clone()),
            Some(input.toolchain.sideloadify.sha256.to_ascii_lowercase()),
        )
    } else {
        (None, None)
    };
    InstallPlan {
        schema_version: INSTALL_PLAN_SCHEMA_VERSION,
        catalog_id: spec.catalog_id.clone(),
        target_version: spec.version.clone(),
        bootstrapper_dll: Some(spec.bootstrapper_dll.clone()),
        bootstrapper_source: Some(input.bootstrapper_source.to_owned()),
        base_directory: input.base_directory.to_owned(),
        patch_archive: Some(format!("patches\\{}", spec.archive_file_name)),
        archive_sha256: Some(input.artifact_sha256.to_owned()),
        seven_zip_executable: Some(input.toolchain.seven_zip_executable.clone()),
        sideloadify_executable,
        sideloadify_sha256,
        bootstrapper_sha256: Some(input.bootstrapper_sha256.to_ascii_lowercase()),
        patched_executable_sha256: input.derived.original_sha256.to_ascii_uppercase(),
        sideloadified_executable_sha256: input.derived.transformed_sha256.to_ascii_uppercase(),
        payload_extractor: input.payload_extractor,
        wimlib_executable: input.wimlib_executable,
        wimlib_sha256: input.wimlib_sha256,
        cached_wim_container: input.cached_wim_container,
        cached_wim_sha256: input.cached_wim_sha256,
        legacy_fixes: Vec::new(),
    }
}

fn build_steam_plan(
    spec: &RuntimeSteamSpec,
    base_directory: &str,
    derived: &DerivedExecutablePins,
    toolchain: &ToolchainPolicy,
    bootstrapper_sha256: Option<&str>,
    legacy_fixes: &[PlannedLegacyFix],
) -> InstallPlan {
    let (sideloadify_executable, sideloadify_sha256) = if spec.sideload_required {
        (
            Some(toolchain.sideloadify.destination.clone()),
            Some(toolchain.sideloadify.sha256.to_ascii_lowercase()),
        )
    } else {
        (None, None)
    };
    let bootstrapper_required = spec.bootstrapper_dll.is_some();
    let needs_overlay_archive = legacy_fixes.iter().any(|fix| fix.archive_source.is_some());
    InstallPlan {
        schema_version: INSTALL_PLAN_SCHEMA_VERSION,
        catalog_id: spec.catalog_id.clone(),
        target_version: spec.version.clone(),
        bootstrapper_dll: spec.bootstrapper_dll.clone(),
        bootstrapper_source: bootstrapper_required
            .then(|| toolchain.bootstrapper.destination.clone()),
        base_directory: base_directory.to_owned(),
        patch_archive: None,
        archive_sha256: None,
        seven_zip_executable: needs_overlay_archive.then(|| toolchain.seven_zip_executable.clone()),
        sideloadify_executable,
        sideloadify_sha256,
        bootstrapper_sha256: bootstrapper_required.then(|| {
            bootstrapper_sha256
                .unwrap_or(&toolchain.bootstrapper.sha256)
                .to_ascii_lowercase()
        }),
        patched_executable_sha256: derived.original_sha256.to_ascii_uppercase(),
        sideloadified_executable_sha256: derived.transformed_sha256.to_ascii_uppercase(),
        payload_extractor: PayloadExtractor::SteamBase,
        wimlib_executable: None,
        wimlib_sha256: None,
        cached_wim_container: None,
        cached_wim_sha256: None,
        legacy_fixes: legacy_fixes.to_vec(),
    }
}

fn prune_after_base_sealed(
    base_directory: &Path,
    working_directory: &Path,
    depot_id: &str,
    manifest_id: &str,
    log_file: &Path,
) {
    match prune_raw_chunks_after_base_completion(
        base_directory,
        working_directory,
        depot_id,
        manifest_id,
    ) {
        Ok(ChunkPruneOutcome::Removed) => note_base_cleanup(
            log_file,
            "[openwf] Pruned Mango's raw chunk cache after sealing the verified unpacked base.",
        ),
        Ok(ChunkPruneOutcome::Absent | ChunkPruneOutcome::BaseNotComplete) => {}
        Err(error) => note_base_cleanup(
            log_file,
            &format!(
                "[openwf] Base was sealed, but reclaiming its redundant raw chunk cache failed: {error}"
            ),
        ),
    }
}

async fn ensure_steam_base(
    root: &Path,
    cache: &Path,
    depot_id: &str,
    manifest_id: &str,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<(PathBuf, String, bool), PrepareError> {
    let working_directory = cache.join("mango-work");
    fs::create_dir_all(&working_directory).map_err(|error| {
        PrepareError::new(
            "prepare_io_failed",
            format!("Could not create the Mango work folder: {error}"),
            true,
        )
    })?;
    let base_relative = relative_base_directory(depot_id, manifest_id)
        .map_err(|message| PrepareError::new("base_identifier_invalid", message, false))?;
    let base_directory = crate::base_cache::base_directory(cache, depot_id, manifest_id)
        .map_err(|message| PrepareError::new("base_identifier_invalid", message, false))?;
    let base_reused = is_reusable_base(&base_directory, depot_id, manifest_id);
    if !base_reused {
        if let Some(handle) = job {
            handle.update(
                "acquiring_base",
                "Downloading the base game into Mango's verified chunk cache.",
                None,
                None,
            );
        }
        let layout = LauncherLayout::new(root);
        let node_executable = layout.node_exe();
        let worker_entry = layout.acquisition_worker_entry();
        if !node_executable.is_file() || !worker_entry.is_file() {
            return Err(PrepareError::new(
                "runtime_incomplete",
                "The acquisition worker or runtime Node executable is missing.",
                false,
            ));
        }
        let request = SteamBaseRequest {
            root_directory: root.to_owned(),
            node_executable,
            worker_entry,
            working_directory: working_directory.clone(),
            install_directory: base_directory.clone(),
            depot_id: depot_id.to_owned(),
            manifest_id: manifest_id.to_owned(),
            log_file: LauncherLayout::new(root)
                .acquisition_log_dir()
                .join("mango-base.log"),
        };
        acquire_steam_base_controlled(
            &request,
            cancel,
            |progress: &MangoProgress| {
                let (phase, message, bytes_done, bytes_total) = match progress.phase {
                    MangoProgressPhase::AcquiringBase => {
                        let message = if let Some(total) = progress.chunks_total {
                            format!(
                                "Downloading the base game: {} of {total} chunks",
                                progress.chunks_done
                            )
                        } else {
                            format!(
                                "Downloading the base game: {} chunks completed",
                                progress.chunks_done
                            )
                        };
                        (
                            "acquiring_base",
                            message,
                            progress.bytes_done,
                            progress.bytes_total,
                        )
                    }
                    MangoProgressPhase::VerifyingBase => (
                        "verifying_base",
                        "Verifying base game data".to_owned(),
                        None,
                        None,
                    ),
                    MangoProgressPhase::UnpackingBase => (
                        "unpacking_base",
                        "Mango is unpacking the cached base game; this fallback can take several minutes"
                            .to_owned(),
                        None,
                        None,
                    ),
                    MangoProgressPhase::NativeUnpackingBase => (
                        "unpacking_base",
                        format!(
                            "Unpacking the verified base game on all available CPU cores: {} of {} chunks",
                            progress.chunks_done,
                            progress.chunks_total.unwrap_or(0)
                        ),
                        progress.bytes_done,
                        progress.bytes_total,
                    ),
                };
                if let Some(handle) = job {
                    handle.update(phase, message, bytes_done, bytes_total);
                }
            },
        )
        .await
        .map_err(prepare_error_from_mango)?;
        if !base_directory.join(GAME_EXECUTABLE).is_file() {
            return Err(PrepareError::new(
                "base_missing_executable",
                "Mango exited without the required game executable in the new base.",
                true,
            ));
        }
        write_completion(&base_directory, depot_id, manifest_id).map_err(|message| {
            PrepareError::new(
                "base_completion_failed",
                format!(
                    "Mango finished the base, but its completion record could not be written: {message}"
                ),
                true,
            )
        })?;
    }
    // Reached only for a freshly sealed base or a previously verified marker.
    // Any failure, pause or cancellation in the acquisition above returned
    // early, so incomplete raw chunks are never touched.
    prune_after_base_sealed(
        &base_directory,
        &working_directory,
        depot_id,
        manifest_id,
        &LauncherLayout::new(root)
            .acquisition_log_dir()
            .join("mango-base.log"),
    );
    Ok((base_directory, base_relative, base_reused))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AcquiredPatchArchive {
    bytes: u64,
    sha256: String,
}

fn safe_regular_file_len(path: &Path) -> Option<u64> {
    let metadata = fs::symlink_metadata(path).ok()?;
    (metadata.file_type().is_file() && !crate::file_ops::is_forbidden_link_reparse(path, &metadata))
        .then_some(metadata.len())
}

fn archive_partial_sidecar_exists(destination: &Path, suffix: &str) -> bool {
    let Some(filename) = destination.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    safe_regular_file_len(&destination.with_file_name(format!("{filename}{suffix}"))).is_some()
}

fn complete_patch_is_cached(destination: &Path, expected_size: Option<u64>) -> bool {
    expected_size.is_some_and(|expected| safe_regular_file_len(destination) == Some(expected))
}

/// Paused archive.org transfers may be a single-stream partial in the final
/// path, or the parallel downloader's `.part` and `.parts.json` sidecars.
fn paused_archive_transfer_exists(destination: &Path, expected_size: Option<u64>) -> bool {
    if archive_partial_sidecar_exists(destination, ".part")
        || archive_partial_sidecar_exists(destination, ".parts.json")
    {
        return true;
    }
    safe_regular_file_len(destination)
        .is_some_and(|len| len > 0 && expected_size.is_none_or(|expected| len != expected))
}

fn record_mega_fallback(spec: &RuntimePatchSpec, error: &crate::mega_download::MegaDownloadError) {
    let message = error.message.replace(['\r', '\n'], " ");
    crate::launcher_log::record_process(
        "WARN",
        "patch.mega_fallback",
        &[
            ("catalog_id", spec.catalog_id.as_str()),
            ("version", spec.version.as_str()),
            ("error.code", error.code),
            ("error.message", message.as_str()),
        ],
    );
}

fn cleanup_failed_mega_temporary(spec: &RuntimePatchSpec, destination: &Path) {
    if let Err(error) = crate::mega_download::cleanup_patch_temporary(destination) {
        let message = error.message.replace(['\r', '\n'], " ");
        crate::launcher_log::record_process(
            "WARN",
            "patch.mega_temp_cleanup_failed",
            &[
                ("catalog_id", spec.catalog_id.as_str()),
                ("version", spec.version.as_str()),
                ("error.code", error.code),
                ("error.message", message.as_str()),
            ],
        );
    }
}

async fn acquire_patch_archive(
    spec: &RuntimePatchSpec,
    destination: &Path,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
) -> Result<AcquiredPatchArchive, PrepareError> {
    acquire_patch_archive_impl(spec, destination, job, cancel, None).await
}

async fn acquire_patch_archive_impl(
    spec: &RuntimePatchSpec,
    destination: &Path,
    job: Option<&JobHandle>,
    cancel: Option<&CancelFlag>,
    mega_api_override: Option<&str>,
) -> Result<AcquiredPatchArchive, PrepareError> {
    ensure_not_cancelled(cancel)?;
    let progress_message = format!("Downloading the {} update patch", spec.version);
    if !complete_patch_is_cached(destination, spec.archive_size_bytes)
        && !paused_archive_transfer_exists(destination, spec.archive_size_bytes)
        && let Some(mega_url) = spec.mega_url.as_deref()
    {
        if let Some(handle) = job {
            handle.update(
                "acquiring_patch",
                progress_message.clone(),
                Some(0),
                spec.archive_size_bytes,
            );
        }
        let mega_result = if let Some(api_url) = mega_api_override {
            crate::mega_download::download_patch_archive_from_api(
                mega_url,
                api_url,
                destination,
                spec.archive_size_bytes,
                cancel,
                |done, total| {
                    if let Some(handle) = job {
                        handle.update(
                            "acquiring_patch",
                            progress_message.clone(),
                            Some(done),
                            Some(total),
                        );
                    }
                },
            )
            .await
        } else {
            crate::mega_download::download_patch_archive(
                mega_url,
                destination,
                spec.archive_size_bytes,
                cancel,
                |done, total| {
                    if let Some(handle) = job {
                        handle.update(
                            "acquiring_patch",
                            progress_message.clone(),
                            Some(done),
                            Some(total),
                        );
                    }
                },
            )
            .await
        };
        match mega_result {
            Ok(summary) => {
                if cancel.is_some_and(CancelFlag::is_requested) {
                    return Err(PrepareError::new(
                        "prepare_cancelled",
                        "Preparation was cancelled.",
                        true,
                    ));
                }
                return Ok(AcquiredPatchArchive {
                    bytes: summary.bytes,
                    sha256: summary.sha256,
                });
            }
            Err(error) if error.is_cancelled() || cancel.is_some_and(CancelFlag::is_requested) => {
                cleanup_failed_mega_temporary(spec, destination);
                return Err(PrepareError::new(
                    "prepare_cancelled",
                    "Preparation was cancelled.",
                    true,
                ));
            }
            Err(error) => {
                cleanup_failed_mega_temporary(spec, destination);
                record_mega_fallback(spec, &error);
                if let Some(handle) = job {
                    handle.update(
                        "acquiring_patch",
                        "Switching to archive mirror for patch download",
                        None,
                        spec.archive_size_bytes,
                    );
                }
            }
        }
    }
    let artifact = download(
        &DownloadRequest {
            url: spec.archive_url.clone(),
            destination: destination.to_path_buf(),
            expected_size: spec.archive_size_bytes,
            expected_sha256: None,
        },
        cancel,
        |progress| {
            if let Some(handle) = job {
                handle.update(
                    "acquiring_patch",
                    progress_message.clone(),
                    Some(progress.bytes_done),
                    progress.bytes_total,
                );
            }
        },
    )
    .await
    .map_err(|error| {
        if error.is_cancelled() {
            PrepareError::new("prepare_cancelled", "Preparation was cancelled.", true)
        } else {
            PrepareError::new(error.code, error.message, error.retryable)
        }
    })?;
    Ok(AcquiredPatchArchive {
        bytes: artifact.bytes,
        sha256: artifact.sha256,
    })
}

/// Prepare one catalog-derived update patch and write its verified cache plan.
pub async fn prepare_generic_directory(
    root: &Path,
    spec: RuntimePatchSpec,
    job: Option<&JobHandle>,
) -> Result<PrepareReceipt, PrepareError> {
    let cancel = job.map(JobHandle::cancel_flag);
    let toolchain = load_toolchain_policy().map_err(|error| {
        PrepareError::new(
            "prepare_toolchain_invalid",
            format!("The bundled setup-tool policy is invalid: {error}"),
            false,
        )
    })?;
    let layout = LauncherLayout::new(root);
    let cache = layout.cache_dir();
    for dir in ["plans", "patches"] {
        fs::create_dir_all(cache.join(dir)).map_err(|error| {
            PrepareError::new(
                "prepare_io_failed",
                format!("Could not create preparation folders: {error}"),
                true,
            )
        })?;
    }
    // Validate the extraction tool before any base or multi-gigabyte patch
    // transfer starts. A broken local tool must fail fast instead of after
    // tens of gigabytes have already been downloaded.
    ensure_not_cancelled(cancel.as_ref())?;
    ensure_verified_seven_zip(root, &toolchain)?;
    let ((base_directory, base_relative, base_reused), (artifact, destination, bootstrapper)) =
        acquire_base_then_patch(
            cancel.as_ref(),
            || {
                ensure_steam_base(
                    root,
                    &cache,
                    &spec.depot_id,
                    &spec.base_manifest_id,
                    job,
                    cancel.as_ref(),
                )
            },
            || async {
                if spec.sideload_required {
                    acquire_setup_tool(
                        root,
                        "Sideloadify",
                        &toolchain.sideloadify,
                        job,
                        cancel.as_ref(),
                    )
                    .await?;
                }
                let bootstrapper =
                    acquire_active_bootstrapper(root, &toolchain, job, cancel.as_ref()).await?;
                let destination_relative = format!("patches\\{}", spec.archive_file_name);
                let destination = cache_path(root, &destination_relative)?;
                if let Some(expected_size) = spec.archive_size_bytes {
                    let already_present = fs::symlink_metadata(&destination)
                        .ok()
                        .filter(|metadata| metadata.file_type().is_file())
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    ensure_prepare_patch_disk_space(
                        root,
                        &spec.version,
                        expected_size.saturating_sub(already_present),
                        expected_size,
                        &spec.method,
                    )?;
                }
                if let Some(handle) = job {
                    handle.update(
                        "acquiring_patch",
                        format!("Acquiring and inspecting the {} update patch", spec.version),
                        None,
                        spec.archive_size_bytes,
                    );
                }
                let artifact =
                    acquire_patch_archive(&spec, &destination, job, cancel.as_ref()).await?;
                Ok::<_, PrepareError>((artifact, destination, bootstrapper))
            },
        )
        .await?;
    ensure_prepare_patch_disk_space(root, &spec.version, 0, artifact.bytes, &spec.method)?;
    let seven_zip = root_path(root, &toolchain.seven_zip_executable)?;
    if let Some(handle) = job {
        handle.update(
            "inspecting_archive",
            "Inspecting the acquired patch layout",
            None,
            None,
        );
    }
    let stamp = chrono::Utc::now().timestamp_millis();
    let inspection = cache
        .join("generic-inspect")
        .join(format!("{}-{stamp}", spec.version));
    let payload = inspection.join("payload");
    let sideloadify = spec
        .sideload_required
        .then(|| root_path(root, &toolchain.sideloadify.destination))
        .transpose()?;
    let scratch_executable = inspection.join("derivation").join("Warframe.x64.exe");
    let (payload_extractor, wimlib_executable_relative, wimlib_sha256, wimlib_absolute) = match spec
        .method
    {
        PatchMethod::Directory7z => (PayloadExtractor::Directory7z, None, None, None),
        PatchMethod::Wim7z => {
            let paths = ensure_wimlib(root, &seven_zip, cancel.as_ref())
                .await
                .map_err(|error| PrepareError::new(error.code, error.message, error.retryable))?;
            (
                PayloadExtractor::Wim7z,
                Some(toolchain.wimlib_executable_cache_path()),
                Some(toolchain.wimlib.executable.sha256.to_ascii_lowercase()),
                Some(paths.executable),
            )
        }
    };
    let cached_wim_relative = (spec.method == PatchMethod::Wim7z)
        .then(|| format!("wim-cache\\{}.wim", artifact.sha256.to_ascii_lowercase()));
    let cached_wim_destination = cached_wim_relative
        .as_deref()
        .map(|relative| cache_path(root, relative))
        .transpose()?;
    let inspection_result = {
        let seven_zip = seven_zip.clone();
        let destination = destination.clone();
        let payload = payload.clone();
        let sideloadify = sideloadify.clone();
        let spec_for_extract = spec.clone();
        let inspection = inspection.clone();
        let wimlib_absolute = wimlib_absolute.clone();
        let wim_cache_destination = cached_wim_destination.clone();
        tokio::task::spawn_blocking(move || {
            inspect_generic_payload(
                &seven_zip,
                &destination,
                &spec_for_extract,
                sideloadify.as_deref(),
                &inspection,
                &payload,
                &scratch_executable,
                wimlib_absolute.as_deref(),
                wim_cache_destination.as_deref(),
            )
        })
        .await
    };
    let cleanup = remove_inspection_scratch(&inspection);
    let inspected = match inspection_result {
        Ok(Ok(inspected)) => inspected,
        Ok(Err(error)) => {
            let mut prepare_error = PrepareError::new(error.code, error.message, false);
            if let Err(cleanup_error) = &cleanup {
                prepare_error.detail = Some(format!(
                    "Temporary inspection folder cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(prepare_error);
        }
        Err(error) => {
            let mut prepare_error = PrepareError::new(
                "archive_inspection_failed",
                format!("Patch inspection task failed: {error}"),
                true,
            );
            if let Err(cleanup_error) = &cleanup {
                prepare_error.detail = Some(format!(
                    "Temporary inspection folder cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(prepare_error);
        }
    };
    let mut cached_wim_guard = PreparedWimCleanupGuard::new(
        root,
        if inspected.cached_wim_sha256.is_some() {
            cached_wim_destination.clone()
        } else {
            None
        },
    );
    if let Err(error) = cleanup {
        return Err(PrepareError::new(
            "prepare_cleanup_failed",
            format!("The temporary archive inspection folder could not be removed: {error}"),
            true,
        ));
    }
    ensure_not_cancelled(cancel.as_ref())?;
    let derived = inspected.pins;
    let cached_wim_sha256 = inspected.cached_wim_sha256;

    if let Some(handle) = job {
        handle.update(
            "writing_plan",
            "Writing the verified cache plan",
            None,
            None,
        );
    }
    let plan = build_update_patch_plan(
        &spec,
        UpdatePatchPlanInput {
            base_directory: &base_relative,
            artifact_sha256: &artifact.sha256,
            derived: &derived,
            toolchain: &toolchain,
            bootstrapper_source: &bootstrapper.source_relative,
            bootstrapper_sha256: &bootstrapper.sha256,
            payload_extractor,
            wimlib_executable: wimlib_executable_relative,
            wimlib_sha256,
            cached_wim_container: cached_wim_sha256.as_ref().and(cached_wim_relative),
            cached_wim_sha256,
        },
    );
    let plan_file = write_install_plan(&cache, &plan)
        .map_err(|message| PrepareError::new("prepare_plan_failed", message, true))?;
    cached_wim_guard.disarm();
    Ok(PrepareReceipt {
        catalog_id: spec.catalog_id,
        version: spec.version,
        plan_file: plan_file.to_string_lossy().into_owned(),
        base_directory: base_directory.to_string_lossy().into_owned(),
        base_reused,
        archive_sha256: Some(artifact.sha256),
    })
}

/// Prepare a direct Steam release from its exact numeric Steam manifest.
///
/// No patch archive is downloaded or extracted. Mango materializes or reuses
/// the per-manifest base, capabilities decide whether Sideloadify runs on an
/// isolated executable copy, and the resulting plan records PayloadExtractor::
/// SteamBase plus the selected Bootstrapper filename.
pub async fn prepare_steam_release(
    root: &Path,
    spec: RuntimeSteamSpec,
    job: Option<&JobHandle>,
) -> Result<PrepareReceipt, PrepareError> {
    let cancel = job.map(JobHandle::cancel_flag);
    let toolchain = load_toolchain_policy().map_err(|error| {
        PrepareError::new(
            "prepare_toolchain_invalid",
            format!("The bundled setup-tool policy is invalid: {error}"),
            false,
        )
    })?;
    let layout = LauncherLayout::new(root);
    let cache = layout.cache_dir();
    for dir in ["plans", "fixes"] {
        fs::create_dir_all(cache.join(dir)).map_err(|error| {
            PrepareError::new(
                "prepare_io_failed",
                format!("Could not create preparation folders: {error}"),
                true,
            )
        })?;
    }
    if spec.sideload_required {
        acquire_setup_tool(
            root,
            "Sideloadify",
            &toolchain.sideloadify,
            job,
            cancel.as_ref(),
        )
        .await?;
    }
    let bootstrapper = if spec.bootstrapper_dll.is_some() {
        Some(acquire_active_bootstrapper(root, &toolchain, job, cancel.as_ref()).await?)
    } else {
        None
    };
    let legacy_fixes = acquire_legacy_fixes(
        root,
        &spec.catalog_id,
        &spec.version,
        &toolchain,
        job,
        cancel.as_ref(),
    )
    .await?;
    if legacy_fixes.iter().any(|fix| fix.archive_source.is_some()) {
        ensure_verified_seven_zip(root, &toolchain)?;
    }
    let (base_directory, base_relative, base_reused) = ensure_steam_base(
        root,
        &cache,
        &spec.depot_id,
        &spec.manifest_id,
        job,
        cancel.as_ref(),
    )
    .await?;
    ensure_not_cancelled(cancel.as_ref())?;
    if let Some(handle) = job {
        handle.update(
            "inspecting_steam_base",
            if spec.sideload_required {
                "Deriving executable hashes from the verified Steam base"
            } else {
                "Hashing the verified Steam base executable"
            },
            None,
            None,
        );
    }
    let source_executable = base_directory.join(GAME_EXECUTABLE);
    let sideloadify = spec
        .sideload_required
        .then(|| root_path(root, &toolchain.sideloadify.destination))
        .transpose()?;
    let stamp = chrono::Utc::now().timestamp_millis();
    let scratch_root = cache
        .join("generic-inspect")
        .join(format!("steam-{}-{stamp}", spec.manifest_id));
    let scratch_executable = scratch_root.join(GAME_EXECUTABLE);
    let derivation = {
        let scratch_executable = scratch_executable.clone();
        tokio::task::spawn_blocking(move || {
            derive_executable_pins_from_file(
                &source_executable,
                sideloadify.as_deref(),
                &scratch_executable,
            )
        })
        .await
    };
    let cleanup = remove_inspection_scratch(&scratch_root);
    let mut derived = match derivation {
        Ok(Ok(pins)) => pins,
        Ok(Err(error)) => {
            let mut prepare_error = PrepareError::new(error.code, error.message, false);
            if let Err(cleanup_error) = &cleanup {
                prepare_error.detail = Some(format!(
                    "Temporary Steam base derivation cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(prepare_error);
        }
        Err(error) => {
            let mut prepare_error = PrepareError::new(
                "base_inspection_failed",
                format!("Steam base executable inspection failed: {error}"),
                true,
            );
            if let Err(cleanup_error) = &cleanup {
                prepare_error.detail = Some(format!(
                    "Temporary Steam base derivation cleanup also failed: {cleanup_error}"
                ));
            }
            return Err(prepare_error);
        }
    };
    if let Err(error) = cleanup {
        return Err(PrepareError::new(
            "prepare_cleanup_failed",
            format!("The temporary Steam base inspection folder could not be removed: {error}"),
            true,
        ));
    }
    if let Some(overlaid) = crate::legacy_fixes::overlaid_executable_sha256(&spec.catalog_id)
        .map_err(|error| PrepareError::new("legacy_fixes_invalid", error, false))?
    {
        if spec.sideload_required {
            return Err(PrepareError::new(
                "legacy_fix_unsupported",
                "This executable-overriding legacy fix cannot be combined with Sideloadify.",
                false,
            ));
        }
        derived = DerivedExecutablePins {
            original_sha256: overlaid.clone(),
            transformed_sha256: overlaid,
        };
    }
    ensure_not_cancelled(cancel.as_ref())?;
    if let Some(handle) = job {
        handle.update(
            "writing_plan",
            "Writing the verified cache plan",
            None,
            None,
        );
    }
    let plan = build_steam_plan(
        &spec,
        &base_relative,
        &derived,
        &toolchain,
        bootstrapper.as_ref().map(|value| value.sha256.as_str()),
        &legacy_fixes,
    );
    let plan_file = write_install_plan(&cache, &plan)
        .map_err(|message| PrepareError::new("prepare_plan_failed", message, true))?;
    Ok(PrepareReceipt {
        catalog_id: spec.catalog_id,
        version: spec.version,
        plan_file: plan_file.to_string_lossy().into_owned(),
        base_directory: base_directory.to_string_lossy().into_owned(),
        base_reused,
        archive_sha256: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DerivedExecutablePins, InstallPlan, PayloadExtractor, PreparedWimCleanupGuard,
        RuntimePatchSpec, UpdatePatchPlanInput, acquire_base_then_patch,
        acquire_patch_archive_impl, build_steam_plan, build_update_patch_plan, cache_path,
        prepare_error_from_mango, prepare_generic_directory, prepare_patch_required_bytes,
        prepare_patch_space_error, write_install_plan,
    };
    use crate::cancel::CancelFlag;
    use crate::catalog_identity::catalog_storage_id;
    use crate::disk_space::DiskSpaceShortfall;
    use crate::generic_install::{
        PatchMethod, RuntimePatchResolution, RuntimeSteamResolution, resolve_runtime_patch,
        resolve_runtime_steam,
    };
    use crate::jobs::JobManager;
    use crate::mango_service::MangoError;
    use crate::toolchain::load_toolchain_policy;
    use aes::Aes128;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ctr::Ctr128BE;
    use ctr::cipher::{KeyIvInit, StreamCipher};
    use openwf_core::catalog::{CatalogEntry, CatalogKind, VersionRelation};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    #[test]
    fn mango_disk_exhaustion_maps_to_structured_actionable_prepare_error() {
        let raw = "Error: ENOSPC: no space left on device, write\n  errno: -4055\n  code: 'ENOSPC'";
        let root = Path::new(r"E:\Launcher");
        let error = prepare_error_from_mango(MangoError::InsufficientDiskSpace(
            DiskSpaceShortfall::new(
                root,
                Some(120_000_000_000),
                Some(500_000_000),
                Some(raw.to_owned()),
                "Not enough free disk space in E:\\Launcher: Mango reported ENOSPC. Already-downloaded chunks remain cached for Resume once space is freed.".to_owned(),
            ),
        ));
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        assert!(error.message.contains("E:\\Launcher"));
        assert!(error.message.contains("remain cached for Resume"));
        assert_eq!(error.detail.as_deref(), Some(raw));
    }

    #[test]
    fn generic_mango_failure_keeps_raw_stderr_as_detail() {
        let raw = "Error: manifest signature was rejected\n  code: 'ERR_ASSERTION'";
        let error = prepare_error_from_mango(MangoError::Exit {
            status: "exit code: 1".to_owned(),
            stderr_tail: raw.to_owned(),
        });
        assert_eq!(error.code, "base_acquisition_failed");
        assert!(error.retryable);
        assert!(error.message.contains("exit code: 1"));
        assert_eq!(error.detail.as_deref(), Some(raw));
    }

    #[test]
    fn patch_prepare_preflight_reserves_download_inspection_and_headroom() {
        let root = Path::new(r"E:\Launcher");
        let headroom = super::PREPARE_SAFETY_HEADROOM_BYTES;
        assert_eq!(
            prepare_patch_required_bytes(5_000_000, 1_000_000, &PatchMethod::Directory7z),
            5_000_000 + 1_000_000 + headroom
        );
        assert_eq!(
            prepare_patch_required_bytes(5_000_000, 1_000_000, &PatchMethod::Wim7z),
            5_000_000 + 2_000_000 + headroom
        );
        let required = prepare_patch_required_bytes(0, 1_000_000, &PatchMethod::Wim7z);
        assert!(prepare_patch_space_error(root, "44.1.4.1", required, required).is_none());
        let error = prepare_patch_space_error(root, "44.1.4.1", required, required - 1)
            .expect("one byte short fails prepare preflight");
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        assert!(error.message.contains("44.1.4.1"));
        assert!(error.message.contains("safety headroom"));
        assert!(error.message.contains("Not enough free disk space"));
        let detail = error.detail.as_deref().unwrap();
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains(r"root=E:\Launcher"));
    }

    #[test]
    fn prepared_wim_guard_removes_only_new_unreferenced_staging_file() {
        let root = tempdir().unwrap();
        let layout = crate::layout::LauncherLayout::new(root.path());
        let owned = layout.wim_cache_dir().join("new.wim");
        std::fs::create_dir_all(owned.parent().unwrap()).unwrap();
        std::fs::write(&owned, b"new wim bytes").unwrap();
        {
            let _guard = PreparedWimCleanupGuard::new(root.path(), Some(owned.clone()));
        }
        assert!(
            !owned.exists(),
            "guard must remove a moved WIM when plan writing never completes"
        );

        let shared = layout.wim_cache_dir().join("keep.wim");
        std::fs::write(&shared, b"shared wim bytes").unwrap();
        let plan = InstallPlan {
            schema_version: crate::install_service::INSTALL_PLAN_SCHEMA_VERSION,
            catalog_id: "steam:9176710083987114410".to_owned(),
            target_version: "7.3.0".to_owned(),
            bootstrapper_dll: None,
            bootstrapper_source: None,
            bootstrapper_sha256: None,
            base_directory: r"bases\230411-111".to_owned(),
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            patched_executable_sha256: "a".repeat(64),
            sideloadified_executable_sha256: "b".repeat(64),
            payload_extractor: PayloadExtractor::Directory7z,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: Some(r"wim-cache\keep.wim".to_owned()),
            cached_wim_sha256: Some("c".repeat(64)),
            legacy_fixes: Vec::new(),
        };
        let plans = layout.cache_dir().join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::write(
            plans.join("keep.json"),
            serde_json::to_vec_pretty(&plan).unwrap(),
        )
        .unwrap();
        {
            let _guard = PreparedWimCleanupGuard::new(root.path(), Some(shared.clone()));
        }
        assert_eq!(
            std::fs::read(&shared).unwrap(),
            b"shared wim bytes",
            "valid existing plan keeps the moved WIM during rollback"
        );
    }

    #[test]
    fn cache_plan_inputs_cannot_escape_the_launcher_cache() {
        let root = Path::new(r"E:\Launcher");
        assert_eq!(
            cache_path(root, r"patches\44.1.x.7z").expect("safe cache path"),
            root.join("Launcher/cache")
                .join("patches")
                .join("44.1.x.7z")
        );
        for bad in [
            "",
            ".",
            "..",
            r"..\outside",
            r"C:\x",
            "/root",
            r"a\..\b",
            r"..\\tools\\7z.exe",
        ] {
            let error = cache_path(root, bad).expect_err("unsafe cache path");
            assert_eq!(error.code, "prepare_path_invalid", "{bad}");
        }
    }

    fn patch_entry(version: &str) -> CatalogEntry {
        CatalogEntry {
            stable_id: format!("patch:{version}"),
            archive_id: version.to_owned(),
            kind: CatalogKind::UpdatePatch,
            build_label: None,
            version_label: format!("= {version}"),
            version_text: version.to_owned(),
            version_relation: VersionRelation::Exact,
            title: format!("Synthetic patch {version}"),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: Some("9876543210987654321".to_owned()),
            steam_manifest_id: None,
            mega_url: None,
            magnet_uri: Some(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=45.0.x.7z&xl=4096&ws=https%3A%2F%2Farchive.org%2Fdownload%2FFuture%2F45.0.x.7z"
                    .to_owned(),
            ),
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    fn steam_entry(id: &str, version: &str, relation: VersionRelation) -> CatalogEntry {
        CatalogEntry {
            stable_id: format!("steam:{id}"),
            archive_id: id.to_owned(),
            kind: CatalogKind::SteamRelease,
            build_label: None,
            version_label: format!("≈ {version}"),
            version_text: version.to_owned(),
            version_relation: relation,
            title: format!("Synthetic Steam {version}"),
            notes: String::new(),
            note_links: Vec::new(),
            base_manifest_id: None,
            steam_manifest_id: Some(id.to_owned()),
            mega_url: None,
            magnet_uri: None,
            languages: Vec::new(),
            graphics_drivers: Vec::new(),
            cat_labels_magnet: None,
            discovery_warnings: Vec::new(),
        }
    }

    fn fake_derived() -> DerivedExecutablePins {
        DerivedExecutablePins {
            original_sha256: "a".repeat(64),
            transformed_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn future_update_patch_produces_a_valid_stable_id_plan_file() {
        let entry = patch_entry("45.0.0");
        let RuntimePatchResolution::Planned(spec) = resolve_runtime_patch(&entry) else {
            panic!("future patch resolves");
        };
        let toolchain = load_toolchain_policy().unwrap();
        let derived = fake_derived();
        let plan = build_update_patch_plan(
            &spec,
            UpdatePatchPlanInput {
                base_directory: "bases\\230411-9876543210987654321",
                artifact_sha256: &"c".repeat(64),
                derived: &derived,
                toolchain: &toolchain,
                bootstrapper_source: &toolchain.bootstrapper.destination,
                bootstrapper_sha256: &toolchain.bootstrapper.sha256,
                payload_extractor: PayloadExtractor::Directory7z,
                wimlib_executable: None,
                wimlib_sha256: None,
                cached_wim_container: None,
                cached_wim_sha256: None,
            },
        );
        plan.validate().expect("future patch plan is valid");
        assert_eq!(plan.catalog_id, "patch:45.0.0");
        assert_eq!(plan.target_version, "45.0.0");
        assert_eq!(plan.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(plan.payload_extractor, PayloadExtractor::Directory7z);
        assert!(plan.sideloadify_executable.is_some());
        let cache = tempdir().unwrap();
        let path = write_install_plan(cache.path(), &plan).unwrap();
        assert_eq!(path.file_name().unwrap(), "patch-45.0.0.json");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["catalogId"], "patch:45.0.0");
        assert_eq!(value["bootstrapperDll"], "dwmapi.dll");
        assert_eq!(value["payloadExtractor"], "directory7z");
        let decoded: InstallPlan = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(decoded.catalog_id, plan.catalog_id);
        assert_eq!(decoded.target_version, plan.target_version);
    }

    #[test]
    fn future_steam_release_produces_valid_plans_and_capability_boundaries_are_preserved() {
        let entry = steam_entry(
            "9000000000000000045",
            "45.0.0",
            VersionRelation::Approximate,
        );
        let RuntimeSteamResolution::Planned(spec) = resolve_runtime_steam(&entry) else {
            panic!("future Steam release resolves regardless of approximate relation");
        };
        let toolchain = load_toolchain_policy().unwrap();
        let derived = fake_derived();
        let plan = build_steam_plan(
            &spec,
            "bases\\230411-9000000000000000045",
            &derived,
            &toolchain,
            Some(&toolchain.bootstrapper.sha256),
            &[],
        );
        plan.validate().expect("future Steam plan is valid");
        assert_eq!(plan.catalog_id, "steam:9000000000000000045");
        assert_eq!(plan.target_version, "45.0.0");
        assert_eq!(plan.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(plan.payload_extractor, PayloadExtractor::SteamBase);
        assert!(plan.patch_archive.is_none());
        assert!(plan.seven_zip_executable.is_none());
        assert!(plan.sideloadify_executable.is_some());
        let cache = tempdir().unwrap();
        let path = write_install_plan(cache.path(), &plan).unwrap();
        assert_eq!(path.file_name().unwrap(), "steam-9000000000000000045.json");
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["catalogId"], "steam:9000000000000000045");
        assert_eq!(value["bootstrapperDll"], "dwmapi.dll");
        assert_eq!(value["payloadExtractor"], "steamBase");
        assert!(value["patchArchive"].is_null());
        let decoded: InstallPlan = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(decoded.catalog_id, plan.catalog_id);

        for (version, dll, needs_sideload) in [
            ("28.9.9", "wtsapi32.dll", false),
            ("29.0.0", "dwmapi.dll", false),
            ("37.0.6", "dwmapi.dll", false),
            ("38.0.0", "dwmapi.dll", true),
        ] {
            let entry = steam_entry("3210000000000000000", version, VersionRelation::Before);
            let RuntimeSteamResolution::Planned(spec) = resolve_runtime_steam(&entry) else {
                panic!("Steam version resolves: {version}");
            };
            let plan = build_steam_plan(
                &spec,
                "bases\\230411-3210000000000000000",
                &derived,
                &toolchain,
                Some(&toolchain.bootstrapper.sha256),
                &[],
            );
            plan.validate().unwrap();
            assert_eq!(plan.bootstrapper_dll.as_deref(), Some(dll), "{version}");
            assert_eq!(
                plan.sideloadify_executable.is_some(),
                needs_sideload,
                "{version}"
            );
            assert_eq!(
                plan.sideloadify_sha256.is_some(),
                needs_sideload,
                "{version}"
            );
        }
    }

    #[test]
    fn rows_sharing_a_version_text_get_distinct_plan_and_instance_ids() {
        let snapshot: openwf_core::catalog::CatalogSnapshot =
            serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
                .expect("bundled seed snapshot");
        let patch = snapshot
            .entries
            .iter()
            .find(|entry| entry.stable_id == "patch:44.1.0")
            .unwrap();
        let steam = snapshot
            .entries
            .iter()
            .find(|entry| entry.stable_id == "steam:3355344869077358827")
            .unwrap();
        assert_eq!(patch.version_text, steam.version_text);
        let toolchain = load_toolchain_policy().unwrap();
        let derived = fake_derived();
        let RuntimePatchResolution::Planned(patch_spec) = resolve_runtime_patch(patch) else {
            panic!("bundled patch resolves");
        };
        let RuntimeSteamResolution::Planned(steam_spec) = resolve_runtime_steam(steam) else {
            panic!("bundled before-release Steam row resolves");
        };
        let patch_plan = build_update_patch_plan(
            &patch_spec,
            UpdatePatchPlanInput {
                base_directory: "bases\\230411-3355344869077358827",
                artifact_sha256: &"c".repeat(64),
                derived: &derived,
                toolchain: &toolchain,
                bootstrapper_source: &toolchain.bootstrapper.destination,
                bootstrapper_sha256: &toolchain.bootstrapper.sha256,
                payload_extractor: PayloadExtractor::Directory7z,
                wimlib_executable: None,
                wimlib_sha256: None,
                cached_wim_container: None,
                cached_wim_sha256: None,
            },
        );
        let steam_plan = build_steam_plan(
            &steam_spec,
            "bases\\230411-3355344869077358827",
            &derived,
            &toolchain,
            Some(&toolchain.bootstrapper.sha256),
            &[],
        );
        let cache = tempdir().unwrap();
        let patch_path = write_install_plan(cache.path(), &patch_plan).unwrap();
        let steam_path = write_install_plan(cache.path(), &steam_plan).unwrap();
        assert_ne!(patch_path, steam_path);
        assert_eq!(patch_path.file_name().unwrap(), "patch-44.1.0.json");
        assert_eq!(
            steam_path.file_name().unwrap(),
            "steam-3355344869077358827.json"
        );
        let patch_id = catalog_storage_id(&patch_plan.catalog_id).unwrap();
        let steam_id = catalog_storage_id(&steam_plan.catalog_id).unwrap();
        assert_eq!(patch_id, "patch-44.1.0");
        assert_eq!(steam_id, "steam-3355344869077358827");
        assert_ne!(patch_id, steam_id);
        let loaded_patch: InstallPlan =
            serde_json::from_slice(&std::fs::read(&patch_path).unwrap()).unwrap();
        let loaded_steam: InstallPlan =
            serde_json::from_slice(&std::fs::read(&steam_path).unwrap()).unwrap();
        assert_eq!(loaded_patch.catalog_id, "patch:44.1.0");
        assert_eq!(loaded_steam.catalog_id, "steam:3355344869077358827");
        assert_eq!(loaded_patch.target_version, "44.1.0");
        assert_eq!(loaded_steam.target_version, "44.1.0");

        let mut keys = std::collections::HashSet::new();
        for entry in &snapshot.entries {
            let key = catalog_storage_id(&entry.stable_id).expect("safe key");
            assert!(
                keys.insert(key),
                "duplicate storage key for {}",
                entry.stable_id
            );
        }
    }

    fn synthetic_update_patch_spec() -> RuntimePatchSpec {
        RuntimePatchSpec {
            catalog_id: "patch:45.0.0".to_owned(),
            version: "45.0.0".to_owned(),
            bootstrapper_dll: "dwmapi.dll".to_owned(),
            sideload_required: true,
            base_manifest_id: "9876543210987654321".to_owned(),
            depot_id: "230411".to_owned(),
            archive_url: "https://example.invalid/synthetic.7z".to_owned(),
            mega_url: None,
            archive_file_name: "synthetic.7z".to_owned(),
            archive_size_bytes: Some(4096),
            torrent_info_hash: "0".repeat(40),
            method: PatchMethod::Directory7z,
        }
    }

    #[tokio::test]
    async fn update_patch_preparation_fails_fast_on_missing_extraction_tool() {
        let root = tempdir().unwrap();
        let manager = JobManager::new();
        let job = manager.create_for_catalog("prepare", "45.0.0", "patch:45.0.0");
        let error =
            prepare_generic_directory(root.path(), synthetic_update_patch_spec(), Some(&job))
                .await
                .expect_err("missing synthetic 7-Zip stops before any network work");
        assert_eq!(error.code, "seven_zip_missing");
        assert_eq!(
            std::fs::read_dir(root.path().join("Launcher/cache").join("patches"))
                .unwrap()
                .count(),
            0,
            "neither base nor patch acquisition may begin with a broken toolchain"
        );
    }

    #[tokio::test]
    async fn paused_update_patch_preparation_stops_before_base_or_patch_acquisition() {
        let root = tempdir().unwrap();
        let manager = JobManager::new();
        let job = manager.create_for_catalog("prepare", "45.0.0", "patch:45.0.0");
        job.request_pause();
        let error =
            prepare_generic_directory(root.path(), synthetic_update_patch_spec(), Some(&job))
                .await
                .expect_err("paused preparation does not start");
        assert_eq!(error.code, "prepare_cancelled");
        job.finish_interrupted();
        assert_eq!(job.view().status, "paused");
        assert_eq!(
            std::fs::read_dir(root.path().join("Launcher/cache").join("patches"))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn base_before_patch_order_survives_a_pause_and_a_resumed_run() {
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let patch_calls = Arc::new(AtomicUsize::new(0));
        let cancel = CancelFlag::new();
        let cancel_after_base = cancel.clone();
        let order_for_base = order.clone();
        let patch_calls_for_first = patch_calls.clone();
        let paused: Result<((), ()), _> = acquire_base_then_patch(
            Some(&cancel),
            || async move {
                order_for_base.lock().unwrap().push("base");
                cancel_after_base.request();
                Ok(())
            },
            || async move {
                patch_calls_for_first.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;
        assert_eq!(
            paused
                .expect_err("pause after base stops before patch")
                .code,
            "prepare_cancelled"
        );
        assert_eq!(patch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(*order.lock().unwrap(), vec!["base"]);

        let order_for_base = order.clone();
        let order_for_patch = order.clone();
        let patch_calls_for_resume = patch_calls.clone();
        acquire_base_then_patch(
            None,
            || async move {
                order_for_base.lock().unwrap().push("base");
                Ok(())
            },
            || async move {
                patch_calls_for_resume.fetch_add(1, Ordering::SeqCst);
                order_for_patch.lock().unwrap().push("patch");
                Ok(())
            },
        )
        .await
        .expect("resumed run completes both phases");
        assert_eq!(*order.lock().unwrap(), vec!["base", "base", "patch"]);
        assert_eq!(patch_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn u8_plan_serializes_no_bootstrapper_and_verified_webserver_launch_is_separate() {
        let entry = steam_entry("9176710083987114410", "7.3.0", VersionRelation::Approximate);
        let RuntimeSteamResolution::Planned(spec) = resolve_runtime_steam(&entry) else {
            panic!("verified < U8 Steam row resolves");
        };
        assert_eq!(spec.bootstrapper_dll, None);
        let toolchain = load_toolchain_policy().unwrap();
        let derived = fake_derived();
        let plan = build_steam_plan(
            &spec,
            "bases\\230411-9176710083987114410",
            &derived,
            &toolchain,
            Some(&toolchain.bootstrapper.sha256),
            &[],
        );
        plan.validate().expect("no-DLL plan is valid");
        assert_eq!(plan.bootstrapper_dll, None);
        assert_eq!(plan.bootstrapper_source, None);
        assert_eq!(plan.bootstrapper_sha256, None);
        let cache = tempdir().unwrap();
        let path = write_install_plan(cache.path(), &plan).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(value["bootstrapperDll"].is_null());
        assert!(value["bootstrapperSource"].is_null());
        assert!(value["bootstrapperSha256"].is_null());
        assert_eq!(value["sideloadifyExecutable"], serde_json::Value::Null);
        assert_eq!(value["legacyFixes"], serde_json::json!([]));
        let decoded: InstallPlan = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        decoded.validate().expect("round-tripped no-DLL plan");
        assert_eq!(decoded.bootstrapper_dll, None);
        assert_eq!(
            crate::legacy_fixes::game_arguments(&decoded.catalog_id, 18080).unwrap(),
            vec!["-webserver:http://127.0.0.1:18080/api/".to_owned()]
        );
    }

    #[test]
    fn pinned_supplemental_plan_records_its_declared_id_digest_and_archive() {
        let entry = steam_entry("174676543101364914", "24.2.0", VersionRelation::Approximate);
        let RuntimeSteamResolution::Planned(spec) = resolve_runtime_steam(&entry) else {
            panic!("verified supplemental Steam row resolves");
        };
        let toolchain = load_toolchain_policy().unwrap();
        let derived = fake_derived();
        let planned = crate::legacy_fixes::PlannedLegacyFix {
            id: "font-patch-24.2.0".to_owned(),
            sha256: "898f6e0612da8db8704cec1999fb76f0d323af5d5a06410dcc6c5438b08b1167".to_owned(),
            archive_source: Some(r"fixes\24.2.0-hacky-font-patch.7z".to_owned()),
            tree_source: None,
            size_bytes: Some(11856),
            destination: ".".to_owned(),
        };
        let plan = build_steam_plan(
            &spec,
            "bases\\230411-174676543101364914",
            &derived,
            &toolchain,
            Some(&toolchain.bootstrapper.sha256),
            &[planned],
        );
        plan.validate().expect("pinned supplemental plan is valid");
        assert_eq!(plan.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(plan.seven_zip_executable.is_some());
        assert_eq!(plan.legacy_fixes.len(), 1);
        assert_eq!(plan.legacy_fixes[0].id, "font-patch-24.2.0");
        let cache = tempdir().unwrap();
        let path = write_install_plan(cache.path(), &plan).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["legacyFixes"][0]["id"], "font-patch-24.2.0");
        assert_eq!(
            value["legacyFixes"][0]["sha256"],
            "898f6e0612da8db8704cec1999fb76f0d323af5d5a06410dcc6c5438b08b1167"
        );
        let mut rejected = plan;
        rejected.legacy_fixes[0].sha256 = "0".repeat(64);
        assert!(
            rejected
                .validate()
                .expect_err("a changed digest cannot match the pinned declaration")
                .contains("does not match its pinned declaration")
        );
    }

    #[tokio::test]
    async fn dynamic_bootstrapper_0143_resolves_for_steam_and_patch_prepare_plans() {
        let policy = load_toolchain_policy().unwrap();
        let pinned_size = policy.bootstrapper.size_bytes as usize;
        for (label, size) in [
            ("larger", pinned_size + 257),
            ("same", pinned_size),
            ("smaller", pinned_size.saturating_sub(257).max(1)),
        ] {
            let root = tempdir().unwrap();
            let bytes: Vec<u8> = (0..size)
                .map(|index| ((index * 29 + size) % 251) as u8)
                .collect();
            let cached = root.path().join("OpenWF-Core/Bootstrapper/dwmapi.dll");
            std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
            std::fs::write(&cached, &bytes).unwrap();
            let dynamic_sha = crate::install_service::sha256_file(&cached).unwrap();
            crate::bootstrapper_updates::save_state_for_test(
                root.path(),
                &crate::bootstrapper_updates::BootstrapperState {
                    schema_version: 1,
                    version: "0.14.3".to_owned(),
                    sha256: dynamic_sha.clone(),
                    hotfix: String::new(),
                    hotfix_sha256: String::new(),
                    updated_at: "2026-12-23T00:00:00Z".to_owned(),
                    last_check: None,
                },
            )
            .unwrap();

            let resolved = super::acquire_active_bootstrapper(root.path(), &policy, None, None)
                .await
                .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(resolved.sha256, dynamic_sha, "{label}");
            assert_eq!(resolved.size_bytes, size as u64, "{label}");
            assert_eq!(std::fs::read(&cached).unwrap(), bytes, "{label}");

            let derived = fake_derived();
            let steam = steam_entry(
                "9000000000000000045",
                "45.0.0",
                VersionRelation::Approximate,
            );
            let RuntimeSteamResolution::Planned(steam_spec) = resolve_runtime_steam(&steam) else {
                panic!("synthetic Steam row resolves");
            };
            let steam_plan = build_steam_plan(
                &steam_spec,
                "bases\\230411-9000000000000000045",
                &derived,
                &policy,
                Some(&resolved.sha256),
                &[],
            );
            steam_plan.validate().expect("dynamic Steam plan validates");
            assert_eq!(
                steam_plan.bootstrapper_sha256.as_deref(),
                Some(dynamic_sha.as_str()),
                "{label}"
            );
            assert_eq!(
                steam_plan.bootstrapper_source.as_deref(),
                Some(policy.bootstrapper.destination.as_str()),
                "{label}"
            );

            let patch = patch_entry("45.0.0");
            let RuntimePatchResolution::Planned(patch_spec) = resolve_runtime_patch(&patch) else {
                panic!("synthetic patch row resolves");
            };
            let patch_plan = build_update_patch_plan(
                &patch_spec,
                UpdatePatchPlanInput {
                    base_directory: "bases\\230411-9876543210987654321",
                    artifact_sha256: &"c".repeat(64),
                    derived: &derived,
                    toolchain: &policy,
                    bootstrapper_source: &resolved.source_relative,
                    bootstrapper_sha256: &resolved.sha256,
                    payload_extractor: PayloadExtractor::Directory7z,
                    wimlib_executable: None,
                    wimlib_sha256: None,
                    cached_wim_container: None,
                    cached_wim_sha256: None,
                },
            );
            patch_plan.validate().expect("dynamic patch plan validates");
            assert_eq!(
                patch_plan.bootstrapper_sha256.as_deref(),
                Some(dynamic_sha.as_str()),
                "{label}"
            );
            assert_eq!(
                std::fs::read(&cached).unwrap(),
                bytes,
                "{label}: prepare resolution must not corrupt dwmapi.dll"
            );
        }
    }

    #[tokio::test]
    async fn start_prepare_requires_setup_and_rolls_back_its_job_when_a_session_is_occupied() {
        let root = tempdir().unwrap();
        let unconfigured = std::sync::Arc::new(crate::session_service::AppPaths::new(
            root.path().to_path_buf(),
            true,
        ));
        let jobs = std::sync::Arc::new(JobManager::new());
        let catalog = std::sync::Arc::new(
            crate::catalog_service::CatalogService::new(std::sync::Arc::clone(&unconfigured))
                .unwrap(),
        );
        let sessions = std::sync::Arc::new(crate::session_service::SessionManager::new());
        let error = super::start_prepare_with(
            "patch:44.1.4.1".to_owned(),
            &unconfigured,
            &jobs,
            &catalog,
            &sessions,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "runtime_not_ready");
        assert!(!jobs.has_active());

        let configured = std::sync::Arc::new(crate::session_service::AppPaths::new(
            root.path().join("configured"),
            false,
        ));
        let catalog = std::sync::Arc::new(
            crate::catalog_service::CatalogService::new(std::sync::Arc::clone(&configured))
                .unwrap(),
        );
        sessions.mark_starting_for_test("occupied");
        let error = super::start_prepare_with(
            "patch:44.1.4.1".to_owned(),
            &configured,
            &jobs,
            &catalog,
            &sessions,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "prepare_session_active");
        assert!(!jobs.has_active(), "refused prepare must roll back its job");
    }

    #[tokio::test]
    async fn mismatched_bootstrapper_cache_is_removed_before_a_fresh_seed_download() {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let seed_bytes = b"bundled seed bootstrapper bytes".to_vec();
        let seed_sha = format!("{:x}", Sha256::digest(&seed_bytes));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let served = seed_bytes.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0, "client closed before sending a request");
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(
                !request.contains("\r\nrange:"),
                "fresh seed download must not send HTTP Range against a mismatched version: {request}"
            );
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                served.len()
            );
            stream.write_all(headers.as_bytes()).unwrap();
            stream.write_all(&served).unwrap();
            stream.flush().unwrap();
        });

        let mut policy = load_toolchain_policy().unwrap();
        policy.bootstrapper.url = format!("http://{address}/seed.dll");
        policy.bootstrapper.size_bytes = seed_bytes.len() as u64;
        policy.bootstrapper.sha256 = seed_sha.clone();
        let root = tempdir().unwrap();
        let cached = root.path().join("OpenWF-Core/Bootstrapper/dwmapi.dll");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        let mismatched = b"newer 0.14.3 bytes different from both the state pin and seed";
        std::fs::write(&cached, mismatched).unwrap();
        crate::bootstrapper_updates::save_state_for_test(
            root.path(),
            &crate::bootstrapper_updates::BootstrapperState {
                schema_version: 1,
                version: "0.14.3".to_owned(),
                sha256: "b".repeat(64),
                hotfix: String::new(),
                hotfix_sha256: String::new(),
                updated_at: "2026-12-23T00:00:00Z".to_owned(),
                last_check: None,
            },
        )
        .unwrap();
        let prepared = super::acquire_active_bootstrapper(root.path(), &policy, None, None)
            .await
            .expect("bundled seed download replaces the mismatched cache");
        server.join().unwrap();
        assert_eq!(prepared.sha256, seed_sha);
        assert_eq!(prepared.size_bytes, seed_bytes.len() as u64);
        assert_eq!(std::fs::read(&cached).unwrap(), seed_bytes);
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn request_target(request: &str) -> &str {
        request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
    }

    fn request_host(request: &str) -> String {
        request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("host")
                    .then(|| value.trim().to_owned())
            })
            .expect("loopback request carries Host header")
    }

    fn requested_range(request: &str) -> Option<(u64, u64)> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            let range = value.trim().strip_prefix("bytes=")?;
            let (start, end) = range.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()?))
        })
    }

    fn read_loopback_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let count = stream.read(&mut buffer).unwrap_or(0);
            if count == 0 {
                return String::new();
            }
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let count = stream.read(&mut buffer).unwrap_or(0);
            if count == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn respond_loopback(
        stream: &mut TcpStream,
        status: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) {
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    struct PatchLoopbackServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        accept: Option<JoinHandle<()>>,
        connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Drop for PatchLoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(accept) = self.accept.take() {
                let _ = accept.join();
            }
            let handles: Vec<_> = {
                let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *connections)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn serve_patch_loopback<F>(handler: F) -> PatchLoopbackServer
    where
        F: Fn(TcpStream, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind patch test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("patch test address");
        let stop = Arc::new(AtomicBool::new(false));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<dyn Fn(TcpStream, String) + Send + Sync> = Arc::new(handler);
        let accept_stop = Arc::clone(&stop);
        let accept_connections = Arc::clone(&connections);
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = Arc::clone(&handler);
                        let connections = Arc::clone(&accept_connections);
                        let connection = thread::spawn(move || {
                            let mut stream = stream;
                            let _ = stream.set_nonblocking(false);
                            let request = read_loopback_request(&mut stream);
                            if !request.is_empty() {
                                handler(stream, request);
                            }
                        });
                        connections
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(connection);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        PatchLoopbackServer {
            base_url: format!("http://{address}"),
            stop,
            accept: Some(accept),
            connections,
        }
    }

    fn serve_archive(body: Arc<Vec<u8>>, requests: Arc<Mutex<Vec<String>>>) -> PatchLoopbackServer {
        let total = body.len() as u64;
        serve_patch_loopback(move |mut stream, request| {
            requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request.clone());
            if request.starts_with("HEAD ") {
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", total.to_string()),
                    ],
                    &[],
                );
                return;
            }
            if let Some((start, end)) = requested_range(&request) {
                if end >= total {
                    respond_loopback(&mut stream, "416 Range Not Satisfiable", &[], &[]);
                    return;
                }
                let slice = &body[start as usize..=end as usize];
                respond_loopback(
                    &mut stream,
                    "206 Partial Content",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", slice.len().to_string()),
                        ("Content-Range", format!("bytes {start}-{end}/{total}")),
                    ],
                    slice,
                );
            } else {
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", body.len().to_string()),
                    ],
                    &body,
                );
            }
        })
    }

    fn mega_fixture(plaintext: &[u8]) -> (String, Vec<u8>) {
        let key: [u8; 32] =
            std::array::from_fn(|index| (index as u8).wrapping_mul(13).wrapping_add(7));
        let encoded = URL_SAFE_NO_PAD.encode(key);
        let mega_url = format!("https://mega.nz/file/1gAFzTaI#{encoded}");
        let link = crate::mega_download::MegaFileLink::parse(&mega_url)
            .expect("synthetic Mega fixture link parses");
        let mut cipher = Ctr128BE::<Aes128>::new((&link.key).into(), (&link.iv).into());
        let mut ciphertext = plaintext.to_vec();
        cipher.apply_keystream(&mut ciphertext);
        (mega_url, ciphertext)
    }

    fn mega_api_body(request: &str, total: u64) -> String {
        let download_url = format!("http://{}/mega/download", request_host(request));
        format!(r#"[{{"g":"{download_url}","s":{total}}}]"#)
    }

    fn patch_spec(
        mega_url: Option<String>,
        archive_url: String,
        archive_size_bytes: u64,
    ) -> RuntimePatchSpec {
        let mut spec = synthetic_update_patch_spec();
        spec.mega_url = mega_url;
        spec.archive_url = archive_url;
        spec.archive_size_bytes = Some(archive_size_bytes);
        spec
    }

    fn patch_destination(root: &Path) -> PathBuf {
        let destination = root
            .join("Launcher")
            .join("cache")
            .join("patches")
            .join("synthetic.7z");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        destination
    }

    #[tokio::test]
    async fn mega_first_patch_download_succeeds_without_archive_fallback() {
        let plaintext = b"mega-first synthetic update patch".repeat(600);
        let total = plaintext.len() as u64;
        let (mega_url, ciphertext) = mega_fixture(&plaintext);
        let ciphertext = Arc::new(ciphertext);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(
            Arc::new(b"archive fallback must not be used".to_vec()),
            Arc::clone(&archive_requests),
        );
        let mega_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&mega_requests);
        let server_ciphertext = Arc::clone(&ciphertext);
        let mega = serve_patch_loopback(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(target.clone());
            if target == "/cs" {
                let body = mega_api_body(&request, total);
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
            } else {
                assert_eq!(target, "/mega/download");
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[("Content-Length", server_ciphertext.len().to_string())],
                    &server_ciphertext,
                );
            }
        });
        let api_url = format!("{}/cs", mega.base_url);
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        let spec = patch_spec(
            Some(mega_url),
            format!("{}/archive.7z", archive.base_url),
            total,
        );
        let manager = JobManager::new();
        let job = manager.create_for_catalog("prepare", "45.0.0", "patch:45.0.0");
        let artifact =
            acquire_patch_archive_impl(&spec, &destination, Some(&job), None, Some(&api_url))
                .await
                .expect("Mega-first acquisition succeeds");
        let view = job.view();
        job.finish_interrupted();
        drop(mega);
        drop(archive);
        assert_eq!(artifact.bytes, total);
        assert_eq!(artifact.sha256, sha256_hex(&plaintext));
        assert_eq!(fs::read(&destination).unwrap(), plaintext);
        assert!(
            archive_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "the archive fallback URL must not be contacted when Mega succeeds"
        );
        assert!(
            mega_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|target| target == "/cs")
        );
        assert!(
            !destination
                .with_file_name("synthetic.7z.mega.part")
                .exists()
        );
        assert_eq!(view.bytes_done, Some(total));
        assert_eq!(view.bytes_total, Some(total));
        assert_eq!(view.phase, "acquiring_patch");
    }

    #[tokio::test]
    async fn complete_cached_patch_is_reused_without_contacting_mega_or_archive() {
        let plaintext = b"already complete cached update patch".repeat(200);
        let total = plaintext.len() as u64;
        let (mega_url, _) = mega_fixture(&plaintext);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(
            Arc::new(b"fallback content must not be downloaded".to_vec()),
            Arc::clone(&archive_requests),
        );
        let mega_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&mega_requests);
        let mega = serve_patch_loopback(move |mut stream, request| {
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request_target(&request).to_owned());
            respond_loopback(&mut stream, "500 Must Not Be Called", &[], &[]);
        });
        let api_url = format!("{}/cs", mega.base_url);
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        fs::write(&destination, &plaintext).unwrap();
        let spec = patch_spec(
            Some(mega_url),
            format!("{}/archive.7z", archive.base_url),
            total,
        );
        let artifact = acquire_patch_archive_impl(&spec, &destination, None, None, Some(&api_url))
            .await
            .expect("complete cached patch must be reused");
        drop(mega);
        drop(archive);
        assert_eq!(artifact.bytes, total);
        assert_eq!(artifact.sha256, sha256_hex(&plaintext));
        assert_eq!(fs::read(&destination).unwrap(), plaintext);
        assert!(
            mega_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "complete cached patch must not contact Mega"
        );
        assert!(
            archive_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "complete cached patch must not contact archive.org"
        );
    }

    #[tokio::test]
    async fn mega_509_falls_back_to_archive_downloader_and_succeeds() {
        let plaintext = b"archive fallback after Mega HTTP 509".repeat(500);
        let total = plaintext.len() as u64;
        let (mega_url, _) = mega_fixture(&plaintext);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(Arc::new(plaintext.clone()), Arc::clone(&archive_requests));
        let mega_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&mega_requests);
        let mega = serve_patch_loopback(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(target.clone());
            if target == "/cs" {
                let body = mega_api_body(&request, total);
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
            } else {
                respond_loopback(&mut stream, "509 Bandwidth Limit Exceeded", &[], &[]);
            }
        });
        let api_url = format!("{}/cs", mega.base_url);
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        let spec = patch_spec(
            Some(mega_url),
            format!("{}/archive.7z", archive.base_url),
            total,
        );
        let artifact = acquire_patch_archive_impl(&spec, &destination, None, None, Some(&api_url))
            .await
            .expect("Mega 509 must seamlessly fall back to the archive downloader");
        drop(mega);
        drop(archive);
        assert_eq!(artifact.bytes, total);
        assert_eq!(artifact.sha256, sha256_hex(&plaintext));
        assert_eq!(fs::read(&destination).unwrap(), plaintext);
        assert!(
            !destination
                .with_file_name("synthetic.7z.mega.part")
                .exists()
        );
        assert!(
            mega_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|target| target.starts_with("/mega/download"))
        );
        assert!(
            archive_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|request| request.starts_with("GET /archive.7z"))
        );
    }

    #[tokio::test]
    async fn mega_api_error_falls_back_to_archive_downloader_and_succeeds() {
        let plaintext = b"archive fallback after Mega API rejection".repeat(400);
        let total = plaintext.len() as u64;
        let (mega_url, _) = mega_fixture(&plaintext);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(Arc::new(plaintext.clone()), Arc::clone(&archive_requests));
        let mega_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&mega_requests);
        let mega = serve_patch_loopback(move |mut stream, request| {
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request_target(&request).to_owned());
            respond_loopback(
                &mut stream,
                "200 OK",
                &[("Content-Type", "application/json".to_owned())],
                b"[-3]",
            );
        });
        let api_url = format!("{}/cs", mega.base_url);
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        let spec = patch_spec(
            Some(mega_url),
            format!("{}/archive.7z", archive.base_url),
            total,
        );
        let artifact = acquire_patch_archive_impl(&spec, &destination, None, None, Some(&api_url))
            .await
            .expect("Mega API error must seamlessly fall back to archive.org");
        drop(mega);
        drop(archive);
        assert_eq!(artifact.sha256, sha256_hex(&plaintext));
        assert_eq!(artifact.bytes, total);
        assert_eq!(fs::read(&destination).unwrap(), plaintext);
        assert!(
            mega_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|target| target == "/cs")
        );
        assert!(
            archive_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|request| request.starts_with("GET /archive.7z"))
        );
    }

    #[tokio::test]
    async fn cancellation_during_mega_returns_prepare_cancelled_without_fallback() {
        let plaintext = b"cancelled Mega patch bytes".repeat(4_000);
        let total = plaintext.len() as u64;
        let (mega_url, ciphertext) = mega_fixture(&plaintext);
        let ciphertext = Arc::new(ciphertext);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(
            Arc::new(b"archive fallback must not run".to_vec()),
            Arc::clone(&archive_requests),
        );
        let started = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let server_ciphertext = Arc::clone(&ciphertext);
        let server_started = Arc::clone(&started);
        let server_gate = Arc::clone(&gate);
        let mega = serve_patch_loopback(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            if target == "/cs" {
                let body = mega_api_body(&request, total);
                respond_loopback(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
                return;
            }
            assert_eq!(target, "/mega/download");
            let first_end = 4_096.min(server_ciphertext.len());
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_ciphertext.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&server_ciphertext[..first_end]);
            let _ = stream.flush();
            server_started.store(true, Ordering::SeqCst);
            let (lock, ready) = &*server_gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let (next, timeout) = ready
                    .wait_timeout(released, Duration::from_secs(2))
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
                if timeout.timed_out() {
                    break;
                }
            }
            drop(released);
            let _ = stream.write_all(&server_ciphertext[first_end..]);
            let _ = stream.flush();
        });
        let api_url = format!("{}/cs", mega.base_url);
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        let spec = patch_spec(
            Some(mega_url),
            format!("{}/archive.7z", archive.base_url),
            total,
        );
        let cancel = CancelFlag::new();
        let trigger_cancel = cancel.clone();
        let trigger_started = Arc::clone(&started);
        let trigger = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !trigger_started.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            trigger_cancel.request();
        });
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            acquire_patch_archive_impl(&spec, &destination, None, Some(&cancel), Some(&api_url)),
        )
        .await
        .expect("cancelled Mega attempt must return promptly")
        .expect_err("cancelled Mega attempt must not fall back");
        trigger.join().unwrap();
        {
            let (lock, ready) = &*gate;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            ready.notify_all();
        }
        drop(mega);
        drop(archive);
        assert!(started.load(Ordering::SeqCst));
        assert_eq!(error.code, "prepare_cancelled");
        assert!(!destination.exists());
        assert!(
            !destination
                .with_file_name("synthetic.7z.mega.part")
                .exists()
        );
        assert!(
            archive_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "cancelling Mega must not start the archive fallback"
        );
    }

    #[tokio::test]
    async fn paused_archive_part_skips_mega_and_resumes_remaining_ranges() {
        let chunk = 4 * 1024 * 1024_u64;
        let total = chunk * 4 + 1_024;
        let body: Vec<u8> = (0..total)
            .map(|index| ((index.wrapping_mul(17).wrapping_add(3)) % 241) as u8)
            .collect();
        let body = Arc::new(body);
        let expected_sha = sha256_hex(&body);
        let archive_requests = Arc::new(Mutex::new(Vec::new()));
        let archive = serve_archive(Arc::clone(&body), Arc::clone(&archive_requests));
        let root = tempdir().unwrap();
        let destination = patch_destination(root.path());
        let archive_url = format!("{}/archive.7z", archive.base_url);
        let part_path = destination.with_file_name("synthetic.7z.part");
        let checkpoint_path = destination.with_file_name("synthetic.7z.parts.json");
        let completed_chunks = 2_u64;
        let completed_bytes = chunk * completed_chunks;
        let mut partial = vec![0_u8; total as usize];
        partial[..completed_bytes as usize].copy_from_slice(&body[..completed_bytes as usize]);
        fs::write(&part_path, &partial).unwrap();
        let checkpoint = serde_json::json!({
            "schemaVersion": 1,
            "sourceUrl": archive_url,
            "totalBytes": total,
            "chunkSize": chunk,
            "completedRanges": [{
                "start": 0,
                "end": completed_bytes - 1,
            }],
        });
        fs::write(&checkpoint_path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();

        let mega_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&mega_requests);
        let (mega_url, _) = mega_fixture(&[0_u8; 32]);
        let mega = serve_patch_loopback(move |mut stream, request| {
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request_target(&request).to_owned());
            respond_loopback(&mut stream, "500 Mega Must Be Skipped", &[], &[]);
        });
        let api_url = format!("{}/cs", mega.base_url);
        let spec = patch_spec(Some(mega_url), archive_url, total);
        let artifact = acquire_patch_archive_impl(&spec, &destination, None, None, Some(&api_url))
            .await
            .expect("paused archive.org transfer must resume directly");
        drop(mega);
        drop(archive);
        assert_eq!(artifact.bytes, total);
        assert_eq!(artifact.sha256, expected_sha);
        assert_eq!(fs::read(&destination).unwrap(), *body);
        assert!(!part_path.exists());
        assert!(!checkpoint_path.exists());
        assert!(
            mega_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "an existing archive.org partial must skip Mega entirely"
        );
        let mut requested = Vec::new();
        for request in archive_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if request.starts_with("GET ")
                && let Some(range) = requested_range(request)
            {
                requested.push(range);
            }
        }
        requested.sort_unstable();
        assert_eq!(
            requested,
            vec![
                (chunk * 2, chunk * 3 - 1),
                (chunk * 3, chunk * 4 - 1),
                (chunk * 4, total - 1),
            ],
            "archive.org resumed only the chunks not covered by the checkpoint"
        );
    }
}
