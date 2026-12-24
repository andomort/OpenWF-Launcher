//! Read-only cache accounting and explicit, strictly bounded download-cache
//! cleanup. Installed games, player data, backups, runtime, tools, and notices
//! are outside every deletion target.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tauri::State;

use crate::catalog_identity::catalog_storage_id;
use crate::install_service::InstallPlan;
use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};

const BASE_DIRECTORIES: [&str; 2] = ["bases", "mango-work"];
const PATCH_DIRECTORIES: [&str; 2] = ["patches", "wim-cache"];
const ALL_DIRECTORIES: [&str; 4] = ["bases", "mango-work", "patches", "wim-cache"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheUsage {
    pub bytes: u64,
    /// Regular files (hard links are counted at each path).
    pub items: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStorageStatus {
    pub bases: CacheUsage,
    pub patches: CacheUsage,
    /// A prepare, install, or runtime job is active. Cleanup is refused.
    pub jobs_active: bool,
    /// A launcher-owned game session is active. Cleanup is refused.
    pub session_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheClearReceipt {
    pub scope: String,
    pub cleared_bytes: u64,
    pub cleared_items: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheScope {
    Bases,
    Patches,
    All,
}

impl CacheScope {
    fn parse(scope: &str) -> Result<Self, SessionCommandError> {
        match scope {
            "bases" => Ok(Self::Bases),
            "patches" => Ok(Self::Patches),
            "all" => Ok(Self::All),
            _ => Err(cache_error(
                "invalid_cache_scope",
                "Choose bases, patches, or all for cache cleanup.",
                false,
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Bases => "bases",
            Self::Patches => "patches",
            Self::All => "all",
        }
    }

    fn directories(self) -> &'static [&'static str] {
        match self {
            Self::Bases => &BASE_DIRECTORIES,
            Self::Patches => &PATCH_DIRECTORIES,
            Self::All => &ALL_DIRECTORIES,
        }
    }
}

fn cache_error(code: &str, message: impl Into<String>, retryable: bool) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn reparse_error(path: &Path) -> SessionCommandError {
    cache_error(
        "cache_reparse_point",
        format!(
            "Refusing to traverse or delete the symbolic link or junction at {}. No cache files were changed.",
            path.display()
        ),
        false,
    )
}

fn storage_error(action: &str, path: &Path, error: io::Error) -> SessionCommandError {
    cache_error(
        "cache_storage_failed",
        format!("Couldn’t {action} {}: {error}", path.display()),
        true,
    )
}

fn checked_cache_root(root: &Path) -> Result<PathBuf, SessionCommandError> {
    let cache = LauncherLayout::new(root).cache_dir();
    match fs::symlink_metadata(&cache) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&cache, &metadata) => {
            Err(reparse_error(&cache))
        }
        Ok(metadata) if !metadata.is_dir() => Err(cache_error(
            "cache_storage_failed",
            format!("Expected a cache folder at {}.", cache.display()),
            false,
        )),
        Ok(_) => Ok(cache),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(cache),
        Err(error) => Err(storage_error("inspect", &cache, error)),
    }
}

fn inspect_directory(path: &Path) -> Result<CacheUsage, SessionCommandError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(CacheUsage::default()),
        Err(error) => return Err(storage_error("inspect", path, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(path, &metadata) {
        return Err(reparse_error(path));
    }
    if !metadata.is_dir() {
        return Err(cache_error(
            "cache_storage_failed",
            format!("Expected a cache folder at {}.", path.display()),
            false,
        ));
    }
    let mut usage = CacheUsage::default();
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries =
            fs::read_dir(&directory).map_err(|error| storage_error("read", &directory, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| storage_error("read", &directory, error))?;
            let child = entry.path();
            let metadata = fs::symlink_metadata(&child)
                .map_err(|error| storage_error("inspect", &child, error))?;
            if crate::file_ops::is_forbidden_link_reparse(&child, &metadata) {
                return Err(reparse_error(&child));
            }
            if metadata.is_dir() {
                pending.push(child);
            } else if metadata.is_file() {
                usage.bytes = usage.bytes.saturating_add(metadata.len());
                usage.items = usage.items.saturating_add(1);
            } else {
                return Err(cache_error(
                    "cache_storage_failed",
                    format!("Unsupported filesystem entry in cache: {}", child.display()),
                    false,
                ));
            }
        }
    }
    Ok(usage)
}

fn sum_directories(cache: &Path, directories: &[&str]) -> Result<CacheUsage, SessionCommandError> {
    let mut total = CacheUsage::default();
    for name in directories {
        let usage = inspect_directory(&cache.join(name))?;
        total.bytes = total.bytes.saturating_add(usage.bytes);
        total.items = total.items.saturating_add(usage.items);
    }
    Ok(total)
}

pub(crate) fn cache_storage_usage(
    root: &Path,
) -> Result<(CacheUsage, CacheUsage), SessionCommandError> {
    let cache = checked_cache_root(root)?;
    Ok((
        sum_directories(&cache, &BASE_DIRECTORIES)?,
        sum_directories(&cache, &PATCH_DIRECTORIES)?,
    ))
}

struct CachedPlanFile {
    path: PathBuf,
    plan: InstallPlan,
}

/// Files removed by automatic post-install cleanup. Retained inputs describe
/// downloads another valid plan still references, or inputs outside the
/// completed build's own plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InstalledBuildCacheCleanup {
    pub removed_plans: usize,
    pub removed_base: bool,
    pub removed_patch: bool,
    pub removed_wim: bool,
    pub removed_mango_work: bool,
    pub removed_mango_metadata: bool,
    pub preserved_base: bool,
    pub preserved_patch: bool,
    pub preserved_wim: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovableCacheKind {
    Directory,
    File,
}

/// Inspect direct plan JSON files without following links. Invalid JSON is
/// ignored here, matching `list_install_plans`, and is never deleted.
fn inspect_plan_files(cache: &Path) -> Result<Vec<CachedPlanFile>, SessionCommandError> {
    let plans = cache.join("plans");
    let metadata = match fs::symlink_metadata(&plans) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(storage_error("inspect", &plans, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&plans, &metadata) {
        return Err(reparse_error(&plans));
    }
    if !metadata.is_dir() {
        return Err(cache_error(
            "cache_storage_failed",
            format!("Expected a plans folder at {}.", plans.display()),
            false,
        ));
    }
    let entries = fs::read_dir(&plans).map_err(|error| storage_error("read", &plans, error))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| storage_error("read", &plans, error))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|error| storage_error("inspect", &path, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
            return Err(reparse_error(&path));
        }
        if !metadata.is_file()
            || !path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let bytes = fs::read(&path).map_err(|error| storage_error("read", &path, error))?;
        if let Ok(plan) = serde_json::from_slice::<InstallPlan>(&bytes) {
            files.push(CachedPlanFile { path, plan });
        }
    }
    Ok(files)
}

fn cleanup_outside_scope(area: &str, value: &str) -> SessionCommandError {
    cache_error(
        "cache_cleanup_outside_scope",
        format!(
            "Refusing automatic cache cleanup for {value:?}: only paths strictly inside Launcher/cache/{area} are eligible."
        ),
        false,
    )
}

fn scoped_completed_cache_parts(
    area: &str,
    value: &str,
) -> Result<Vec<String>, SessionCommandError> {
    let parts: Vec<&str> = value
        .split(['\\', '/'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.len() < 2
        || !parts[0].eq_ignore_ascii_case(area)
        || parts
            .iter()
            .any(|part| *part == ".." || part.contains(':') || part.contains('\0'))
    {
        return Err(cleanup_outside_scope(area, value));
    }
    Ok(parts.into_iter().map(str::to_owned).collect())
}

/// Normalize cache-relative plan paths for conservative reference matching:
/// separators and "." components are ignored and Windows-style casing is
/// folded. Parent components are rejected rather than resolved.
fn normalized_plan_reference(value: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in value.split(['\\', '/']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') || part.contains('\0') {
            return None;
        }
        parts.push(part.to_lowercase());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn scoped_cache_target_path(cache: &Path, parts: &[String]) -> PathBuf {
    parts
        .iter()
        .fold(cache.to_path_buf(), |path, part| path.join(part))
}

fn checked_cache_area(cache: &Path, area: &str) -> Result<Option<PathBuf>, SessionCommandError> {
    let path = cache.join(area);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) => {
            Err(reparse_error(&path))
        }
        Ok(metadata) if metadata.is_dir() => Ok(Some(path)),
        Ok(_) => Err(cache_error(
            "cache_storage_failed",
            format!("Expected a cache folder at {}.", path.display()),
            false,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error("inspect", &path, error)),
    }
}

/// Walk every entry before automatic cleanup begins. The subsequent bounded
/// delete also uses `remove_tree_checked`; this preflight prevents an earlier
/// sibling from being removed before a later link is discovered.
fn inspect_tree_for_cleanup(directory: &Path) -> Result<(), SessionCommandError> {
    let entries =
        fs::read_dir(directory).map_err(|error| storage_error("read", directory, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| storage_error("read", directory, error))?;
        let child = entry.path();
        let metadata = fs::symlink_metadata(&child)
            .map_err(|error| storage_error("inspect", &child, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&child, &metadata) {
            return Err(reparse_error(&child));
        }
        if metadata.is_dir() {
            inspect_tree_for_cleanup(&child)?;
        } else if !metadata.is_file() {
            return Err(cache_error(
                "cache_cleanup_target_invalid",
                format!(
                    "Unsupported filesystem entry in downloaded cache: {}",
                    child.display()
                ),
                false,
            ));
        }
    }
    Ok(())
}

/// Validate a completed plan's owned input before any plan or cache file is
/// changed. Returns whether the target currently exists. Every existing path
/// component and every directory entry is checked without following links.
fn inspect_removable_cache_target(
    cache: &Path,
    parts: &[String],
    kind: RemovableCacheKind,
) -> Result<bool, SessionCommandError> {
    let Some(area_root) = checked_cache_area(cache, &parts[0])? else {
        return Ok(false);
    };
    let mut current = area_root;
    for (index, part) in parts.iter().enumerate().skip(1) {
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(storage_error("inspect", &current, error)),
        };
        if crate::file_ops::is_forbidden_link_reparse(&current, &metadata) {
            return Err(reparse_error(&current));
        }
        let last = index + 1 == parts.len();
        if !last {
            if !metadata.is_dir() {
                return Err(cache_error(
                    "cache_cleanup_target_invalid",
                    format!("Expected a cache parent folder at {}.", current.display()),
                    false,
                ));
            }
            continue;
        }
        match kind {
            RemovableCacheKind::Directory if metadata.is_dir() => {
                inspect_tree_for_cleanup(&current)?;
            }
            RemovableCacheKind::Directory => {
                return Err(cache_error(
                    "cache_cleanup_target_invalid",
                    format!(
                        "Expected a downloaded base folder at {}.",
                        current.display()
                    ),
                    false,
                ));
            }
            RemovableCacheKind::File if metadata.is_file() => {}
            RemovableCacheKind::File => {
                return Err(cache_error(
                    "cache_cleanup_target_invalid",
                    format!(
                        "Expected a downloaded patch archive file at {}.",
                        current.display()
                    ),
                    false,
                ));
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn base_cache_ids(folder_name: &str) -> Option<(&str, &str)> {
    let (depot_id, manifest_id) = folder_name.split_once('-')?;
    let digits = |value: &str| {
        !value.is_empty() && value.len() <= 24 && value.bytes().all(|byte| byte.is_ascii_digit())
    };
    (digits(depot_id) && digits(manifest_id)).then_some((depot_id, manifest_id))
}

fn base_folder_is_complete_without_following_links(directory: &Path, folder_name: &str) -> bool {
    let Some((depot_id, manifest_id)) = base_cache_ids(folder_name) else {
        return false;
    };
    let regular_file = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
        })
    };
    regular_file(&directory.join(crate::base_cache::GAME_EXECUTABLE))
        && regular_file(&crate::base_cache::marker_path(directory))
        && crate::base_cache::is_reusable_base(directory, depot_id, manifest_id)
}

/// Return true when any direct folder below `bases` is an unfinished base
/// materialization. Unknown folder names are conservatively unfinished.
fn has_incomplete_base_folders(cache: &Path) -> Result<bool, SessionCommandError> {
    let Some(bases) = checked_cache_area(cache, "bases")? else {
        return Ok(false);
    };
    let entries = fs::read_dir(&bases).map_err(|error| storage_error("read", &bases, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| storage_error("read", &bases, error))?;
        let path = entry.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|error| storage_error("inspect", &path, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
            return Err(reparse_error(&path));
        }
        if !metadata.is_dir() {
            continue;
        }
        let folder_name = entry.file_name();
        let Some(folder_name) = folder_name.to_str() else {
            return Ok(true);
        };
        if !base_folder_is_complete_without_following_links(&path, folder_name) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Mango stores resumable raw chunks below
/// `mango-work/depot/<numeric-depot>/chunk`. A non-empty chunk directory is
/// live work from a paused or failed acquisition and must not be discarded by
/// post-install cleanup.
fn mango_work_has_active_chunks(mango_work: &Path) -> Result<bool, SessionCommandError> {
    let depot_root = mango_work.join("depot");
    let metadata = match fs::symlink_metadata(&depot_root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(storage_error("inspect", &depot_root, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(&depot_root, &metadata) {
        return Err(reparse_error(&depot_root));
    }
    if !metadata.is_dir() {
        return Ok(false);
    }
    let depots =
        fs::read_dir(&depot_root).map_err(|error| storage_error("read", &depot_root, error))?;
    for depot in depots {
        let depot = depot.map_err(|error| storage_error("read", &depot_root, error))?;
        let depot_path = depot.path();
        let depot_metadata = fs::symlink_metadata(&depot_path)
            .map_err(|error| storage_error("inspect", &depot_path, error))?;
        if crate::file_ops::is_forbidden_link_reparse(&depot_path, &depot_metadata) {
            return Err(reparse_error(&depot_path));
        }
        if !depot_metadata.is_dir() {
            continue;
        }
        let Some(name) = depot.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let chunk = depot_path.join("chunk");
        let chunk_metadata = match fs::symlink_metadata(&chunk) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(storage_error("inspect", &chunk, error)),
        };
        if crate::file_ops::is_forbidden_link_reparse(&chunk, &chunk_metadata) {
            return Err(reparse_error(&chunk));
        }
        if !chunk_metadata.is_dir() {
            return Err(cache_error(
                "cache_cleanup_target_invalid",
                format!("Expected a Mango chunk folder at {}.", chunk.display()),
                false,
            ));
        }
        let mut chunks =
            fs::read_dir(&chunk).map_err(|error| storage_error("read", &chunk, error))?;
        if chunks.next().is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn mango_manifest_metadata_names(base_parts: &[String]) -> Option<[String; 2]> {
    let folder_name = base_parts.last()?;
    let (depot_id, manifest_id) = base_cache_ids(folder_name)?;
    Some([
        format!("{depot_id}_{manifest_id}.json"),
        format!("{depot_id}_{manifest_id}.manifest"),
    ])
}

/// Bounded cleanup for a successfully committed build. Only the completed
/// build's own current/legacy plan files and its own validated base/patch/WIM
/// targets are eligible. Mango's working tree is removed only when no other
/// valid plan remains to reuse it, no resumable chunks remain, and no
/// incomplete base still needs those chunks. Invalid JSON, reparse points,
/// tools, bootstrapper files, runtime downloads, installed games, server data,
/// and mods are untouched.
pub(crate) fn cleanup_installed_build_cache(
    root: &Path,
    catalog_id: &str,
    target_version: &str,
    keep_download_cache: bool,
) -> Result<InstalledBuildCacheCleanup, SessionCommandError> {
    if keep_download_cache {
        return Ok(InstalledBuildCacheCleanup::default());
    }
    let cache = checked_cache_root(root)?;
    let plans = inspect_plan_files(&cache)?;
    let storage_id = catalog_storage_id(catalog_id).map_err(|message| {
        cache_error(
            "cache_cleanup_invalid_build",
            format!("Automatic cache cleanup received an invalid build identifier: {message}"),
            false,
        )
    })?;
    let current_name = format!("{storage_id}.json");
    let legacy_name = (catalog_id.starts_with("patch:")
        && crate::session_service::validate_instance_id(target_version).is_ok())
    .then(|| format!("{target_version}.json"));
    let mut own_indices = Vec::new();
    let mut current_index = None;
    let mut legacy_index = None;
    for (index, file) in plans.iter().enumerate() {
        let Some(name) = file.path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name.eq_ignore_ascii_case(&current_name) {
            if file.plan.catalog_id == catalog_id {
                own_indices.push(index);
                current_index.get_or_insert(index);
            }
        } else if legacy_name
            .as_deref()
            .is_some_and(|legacy| name.eq_ignore_ascii_case(legacy))
        {
            let matches_catalog = file.plan.catalog_id == catalog_id
                || (file.plan.catalog_id.is_empty() && file.plan.target_version == target_version);
            if matches_catalog {
                own_indices.push(index);
                legacy_index.get_or_insert(index);
            }
        }
    }
    let Some(primary_index) = current_index.or(legacy_index) else {
        return Ok(InstalledBuildCacheCleanup::default());
    };
    let completed = &plans[primary_index].plan;
    let base_parts = scoped_completed_cache_parts("bases", &completed.base_directory)?;
    let base_key = normalized_plan_reference(&completed.base_directory)
        .ok_or_else(|| cleanup_outside_scope("bases", &completed.base_directory))?;
    let patch = match completed.patch_archive.as_deref() {
        Some(value) => {
            let parts = scoped_completed_cache_parts("patches", value)?;
            let key = normalized_plan_reference(value)
                .ok_or_else(|| cleanup_outside_scope("patches", value))?;
            Some((parts, key))
        }
        None => None,
    };
    let wim = match completed.cached_wim_container.as_deref() {
        Some(value) => {
            let parts = scoped_completed_cache_parts("wim-cache", value)?;
            let key = normalized_plan_reference(value)
                .ok_or_else(|| cleanup_outside_scope("wim-cache", value))?;
            Some((parts, key))
        }
        None => None,
    };

    let is_other_plan = |index: usize| !own_indices.contains(&index);
    let base_shared = plans.iter().enumerate().any(|(index, file)| {
        is_other_plan(index)
            && normalized_plan_reference(&file.plan.base_directory).as_deref()
                == Some(base_key.as_str())
    });
    let patch_shared = patch.as_ref().is_some_and(|(_, key)| {
        plans.iter().enumerate().any(|(index, file)| {
            is_other_plan(index)
                && file
                    .plan
                    .patch_archive
                    .as_deref()
                    .and_then(normalized_plan_reference)
                    .as_deref()
                    == Some(key.as_str())
        })
    });
    let wim_shared = wim.as_ref().is_some_and(|(_, key)| {
        plans.iter().enumerate().any(|(index, file)| {
            is_other_plan(index)
                && file
                    .plan
                    .cached_wim_container
                    .as_deref()
                    .and_then(normalized_plan_reference)
                    .as_deref()
                    == Some(key.as_str())
        })
    });
    let mango_parts = vec!["mango-work".to_owned()];
    let no_other_valid_plans = plans.len() == own_indices.len();

    // Complete every possible refusal before removing the first plan file.
    let delete_base = !base_shared
        && inspect_removable_cache_target(&cache, &base_parts, RemovableCacheKind::Directory)?;
    let delete_patch = match patch.as_ref() {
        Some((parts, _)) if !patch_shared => {
            inspect_removable_cache_target(&cache, parts, RemovableCacheKind::File)?
        }
        _ => false,
    };
    let delete_wim = match wim.as_ref() {
        Some((parts, _)) if !wim_shared => {
            inspect_removable_cache_target(&cache, parts, RemovableCacheKind::File)?
        }
        _ => false,
    };
    // Mango keeps small per-manifest metadata and any remaining chunk work in
    // Launcher/cache/mango-work. Other valid plans may still reuse it. Even
    // when this was the final plan, paused chunks or an incomplete base still
    // need Mango's working metadata, so in that case remove only this build's
    // own two manifest files.
    let mut delete_mango_work = false;
    let mut delete_mango_metadata = Vec::new();
    if no_other_valid_plans && let Some(mango_work) = checked_cache_area(&cache, "mango-work")? {
        let active_chunks = mango_work_has_active_chunks(&mango_work)?;
        let incomplete_bases = has_incomplete_base_folders(&cache)?;
        if !active_chunks && !incomplete_bases {
            inspect_tree_for_cleanup(&mango_work)?;
            delete_mango_work = true;
        } else if let Some(names) = mango_manifest_metadata_names(&base_parts) {
            for name in names {
                let parts = vec!["mango-work".to_owned(), name];
                if inspect_removable_cache_target(&cache, &parts, RemovableCacheKind::File)? {
                    delete_mango_metadata.push(scoped_cache_target_path(&cache, &parts));
                }
            }
        }
    }

    let mut removed_plans = 0;
    for &index in &own_indices {
        let path = &plans[index].path;
        match fs::remove_file(path) {
            Ok(()) => removed_plans += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(cache_error(
                    "cache_cleanup_failed",
                    format!(
                        "Couldn’t remove the completed install plan {}: {error}",
                        path.display()
                    ),
                    true,
                ));
            }
        }
    }
    if delete_base {
        remove_tree_checked(&scoped_cache_target_path(&cache, &base_parts))?;
    }
    if delete_patch && let Some((parts, _)) = patch.as_ref() {
        remove_tree_checked(&scoped_cache_target_path(&cache, parts))?;
    }
    if delete_wim && let Some((parts, _)) = wim.as_ref() {
        remove_tree_checked(&scoped_cache_target_path(&cache, parts))?;
    }
    if delete_mango_work {
        remove_tree_checked(&scoped_cache_target_path(&cache, &mango_parts))?;
    }
    let mut removed_mango_metadata = false;
    for path in delete_mango_metadata {
        match fs::remove_file(&path) {
            Ok(()) => removed_mango_metadata = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(cache_error(
                    "cache_cleanup_failed",
                    format!(
                        "Couldn’t remove completed Mango metadata {}: {error}",
                        path.display()
                    ),
                    true,
                ));
            }
        }
    }
    Ok(InstalledBuildCacheCleanup {
        removed_plans,
        removed_base: delete_base,
        removed_patch: delete_patch,
        removed_wim: delete_wim,
        removed_mango_work: delete_mango_work,
        removed_mango_metadata,
        preserved_base: base_shared,
        preserved_patch: patch_shared,
        preserved_wim: wim_shared,
    })
}

fn relative_cache_area(value: &str) -> Option<&str> {
    if value.is_empty() || value.contains(':') || Path::new(value).is_absolute() {
        return None;
    }
    let first = value.split(['\\', '/']).next()?;
    if first.is_empty() || first == "." || first == ".." {
        return None;
    }
    Some(first)
}

fn plan_references_scope(plan: &InstallPlan, scope: CacheScope) -> bool {
    let directories = scope.directories();
    [
        Some(plan.base_directory.as_str()),
        plan.patch_archive.as_deref(),
        plan.cached_wim_container.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(relative_cache_area)
    .any(|area| {
        directories
            .iter()
            .any(|cleared| area.eq_ignore_ascii_case(cleared))
    })
}

/// Remove one inspected tree without following any link. Reparse points are
/// refused before the tree is modified.
fn remove_tree_checked(path: &Path) -> Result<(), SessionCommandError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(storage_error("inspect", path, error)),
    };
    if crate::file_ops::is_forbidden_link_reparse(path, &metadata) {
        return Err(reparse_error(path));
    }
    if metadata.is_dir() {
        let entries = fs::read_dir(path).map_err(|error| storage_error("read", path, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| storage_error("read", path, error))?;
            remove_tree_checked(&entry.path())?;
        }
        fs::remove_dir(path).map_err(|error| {
            cache_error(
                "cache_clear_failed",
                format!("Couldn’t remove cache folder {}: {error}", path.display()),
                true,
            )
        })
    } else if metadata.is_file() {
        fs::remove_file(path).map_err(|error| {
            cache_error(
                "cache_clear_failed",
                format!("Couldn’t remove cached file {}: {error}", path.display()),
                true,
            )
        })
    } else {
        Err(cache_error(
            "cache_storage_failed",
            format!("Unsupported filesystem entry in cache: {}", path.display()),
            false,
        ))
    }
}

pub(crate) fn clear_download_cache_blocking(
    root: &Path,
    scope: CacheScope,
) -> Result<CacheClearReceipt, SessionCommandError> {
    let cache = checked_cache_root(root)?;
    let mut targets = Vec::new();
    let mut cleared = CacheUsage::default();
    // Inspect every target and plan before removing anything. A junction found
    // anywhere therefore leaves all caches and plans unchanged.
    for name in scope.directories() {
        let path = cache.join(name);
        let usage = inspect_directory(&path)?;
        cleared.bytes = cleared.bytes.saturating_add(usage.bytes);
        cleared.items = cleared.items.saturating_add(usage.items);
        targets.push(path);
    }
    let stale_plans: Vec<PathBuf> = inspect_plan_files(&cache)?
        .into_iter()
        .filter(|file| plan_references_scope(&file.plan, scope))
        .map(|file| file.path)
        .collect();
    for path in targets {
        remove_tree_checked(&path)?;
    }
    for path in stale_plans {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(cache_error(
                    "cache_clear_failed",
                    format!(
                        "Couldn’t remove the stale install plan {}: {error}",
                        path.display()
                    ),
                    true,
                ));
            }
        }
    }
    Ok(CacheClearReceipt {
        scope: scope.as_str().to_owned(),
        cleared_bytes: cleared.bytes,
        cleared_items: cleared.items,
    })
}

pub(crate) fn ensure_cache_clear_allowed(
    jobs_active: bool,
    session_active: bool,
) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(cache_error(
            "cache_clear_busy",
            "A job is running. Finish or cancel it before clearing cached downloads.",
            true,
        ));
    }
    if session_active {
        return Err(cache_error(
            "cache_clear_busy",
            "An OpenWF session is running. Stop it before clearing cached downloads.",
            true,
        ));
    }
    Ok(())
}

/// Read disk usage for retained base and patch caches. This never writes or
/// deletes files and never follows symbolic links or junctions.
#[tauri::command]
pub async fn get_cache_storage_status(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<CacheStorageStatus, SessionCommandError> {
    let root = paths.root();
    let (bases, patches) = tokio::task::spawn_blocking(move || cache_storage_usage(&root))
        .await
        .map_err(|error| {
            cache_error(
                "cache_storage_failed",
                format!("Cache storage inspection stopped unexpectedly: {error}"),
                true,
            )
        })??;
    Ok(CacheStorageStatus {
        bases,
        patches,
        jobs_active: jobs.has_active(),
        session_active: sessions.has_active_session().await,
    })
}

/// Permanently clear only the selected download-cache directories and install
/// plans that reference them. Refused while a job or launcher session is active.
#[tauri::command]
pub async fn clear_download_cache(
    scope: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<CacheClearReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "clearing downloaded caches")?;
    let scope = CacheScope::parse(&scope)?;
    sessions.reap_exited_game().await;
    ensure_cache_clear_allowed(jobs.has_active(), sessions.is_occupied().await)?;
    let Ok(_maintenance) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return Err(cache_error(
            "cache_clear_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = paths.root();
    tokio::task::spawn_blocking(move || clear_download_cache_blocking(&root, scope))
        .await
        .map_err(|error| {
            cache_error(
                "cache_clear_failed",
                format!("Cache cleanup stopped unexpectedly: {error}"),
                true,
            )
        })?
}

#[cfg(test)]
mod tests {
    use super::{
        CacheScope, InstalledBuildCacheCleanup, cache_storage_usage, cleanup_installed_build_cache,
        clear_download_cache_blocking, ensure_cache_clear_allowed,
    };
    use crate::jobs::{JobError, JobManager};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::{TempDir, tempdir};

    const BASE_ONE: &[u8] = b"base-one";
    const BASE_TWO: &[u8] = b"base-two-longer";
    const MANGO_CHUNK: &[u8] = b"mango-working-chunk";
    const PATCH_ONE: &[u8] = b"patch-archive-one";
    const PATCH_TWO: &[u8] = b"patch-archive-two";
    const WIM_CACHE: &[u8] = b"wim-cache-bytes";

    fn write(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn plan_json(
        catalog_id: &str,
        target_version: &str,
        base_directory: &str,
        patch_archive: Option<&str>,
    ) -> Vec<u8> {
        let digest = "a".repeat(64);
        let mut value = serde_json::json!({
            "schemaVersion": 1,
            "catalogId": catalog_id,
            "targetVersion": target_version,
            "bootstrapperDll": "dwmapi.dll",
            "bootstrapperSource": "OpenWF-Core\\Bootstrapper\\dwmapi.dll",
            "baseDirectory": base_directory,
            "bootstrapperSha256": digest,
            "patchedExecutableSha256": "b".repeat(64),
            "sideloadifiedExecutableSha256": "c".repeat(64),
        });
        if let Some(patch_archive) = patch_archive {
            value["patchArchive"] = serde_json::json!(patch_archive);
            value["archiveSha256"] = serde_json::json!("d".repeat(64));
            value["sevenZipExecutable"] = serde_json::json!("Launcher\\tools\\7z\\7z.exe");
        }
        serde_json::to_vec_pretty(&value).unwrap()
    }

    fn plan_json_with_wim(
        catalog_id: &str,
        target_version: &str,
        base_directory: &str,
        patch_archive: Option<&str>,
        cached_wim_container: &str,
    ) -> Vec<u8> {
        let mut value: serde_json::Value = serde_json::from_slice(&plan_json(
            catalog_id,
            target_version,
            base_directory,
            patch_archive,
        ))
        .unwrap();
        value["cachedWimContainer"] = serde_json::json!(cached_wim_container);
        value["cachedWimSha256"] = serde_json::json!("e".repeat(64));
        serde_json::to_vec_pretty(&value).unwrap()
    }

    fn fixture() -> (TempDir, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        write(&root, r"Launcher\cache\bases\230411-111\base.bin", BASE_ONE);
        write(&root, r"Launcher\cache\bases\230411-222\base.bin", BASE_TWO);
        write(
            &root,
            r"Launcher\cache\mango-work\230411\chunk.bin",
            MANGO_CHUNK,
        );
        write(&root, r"Launcher\cache\patches\44.1.x.7z", PATCH_ONE);
        write(&root, r"Launcher\cache\patches\44.2.x.7z", PATCH_TWO);
        write(&root, r"Launcher\cache\wim-cache\source.wim", WIM_CACHE);
        write(&root, r"Launcher\tools\7z\7z.exe", b"pinned seven zip");
        write(&root, r"OpenWF-Core\Bootstrapper\dwmapi.dll", b"pinned dll");
        write(
            &root,
            r"Launcher\cache\patch-download\legacy.7z",
            b"legacy patch path",
        );
        write(
            &root,
            r"Launcher\cache\plans\steam-plan.json",
            &plan_json("steam:44.1.4.1", "44.1.4.1", r"bases\230411-111", None),
        );
        write(
            &root,
            r"Launcher\cache\plans\patch-plan.json",
            &plan_json(
                "patch:44.1.4.1",
                "44.1.4.1",
                r"bases\230411-111",
                Some(r"patches\44.1.x.7z"),
            ),
        );
        write(&root, r"Launcher\cache\plans\invalid.json", b"not a plan");
        write(&root, r"Games\44.1.4.1\Warframe.x64.exe", b"game exe");
        write(
            &root,
            r"Games\44.1.4.1\Cache.Windows\index.bin",
            b"game cache",
        );
        write(
            &root,
            r"OpenWF-Core\ServerData\config.json",
            b"{\"httpPort\":18080}",
        );
        write(
            &root,
            r"OpenWF-Core\ServerData\database\account.wt",
            b"player data",
        );
        write(
            &root,
            r"OpenWF-Core\ServerData\backups\player-data\saved.bin",
            b"saved backup",
        );
        write(&root, r"Launcher\runtime\node\node.exe", b"runtime node");
        write(
            &root,
            r"Launcher\runtime\manifest.json",
            b"runtime manifest",
        );
        write(
            &root,
            r"Launcher\runtime\notices\notice-inventory.json",
            b"notices",
        );
        (temp, root)
    }

    fn cleanup_fixture() -> (TempDir, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        write(&root, r"Launcher\cache\bases\230411-111\base.bin", BASE_ONE);
        write(
            &root,
            r"Launcher\cache\bases\230411-111\Warframe.x64.exe",
            b"completed base exe",
        );
        crate::base_cache::write_completion(
            &root.join(r"Launcher\cache\bases\230411-111"),
            "230411",
            "111",
        )
        .unwrap();
        write(&root, r"Launcher\cache\bases\230411-222\base.bin", BASE_TWO);
        write(&root, r"Launcher\cache\patches\completed.7z", PATCH_ONE);
        write(&root, r"Launcher\cache\patches\unrelated.7z", PATCH_TWO);
        write(
            &root,
            r"Launcher\cache\mango-work\230411_111.json",
            b"mango manifest metadata",
        );
        write(
            &root,
            r"Launcher\cache\mango-work\230411_111.manifest",
            b"mango manifest copy",
        );
        write(
            &root,
            r"Launcher\cache\mango-work\depot\230411\key",
            b"mango depot key",
        );
        write(&root, r"Launcher\tools\7z\7z.exe", b"pinned seven zip");
        write(&root, r"OpenWF-Core\Bootstrapper\dwmapi.dll", b"pinned dll");
        write(
            &root,
            r"Launcher\cache\bootstrapper\pinned.bin",
            b"pinned bootstrapper",
        );
        write(
            &root,
            r"Launcher\cache\runtime-download\tool.bin",
            b"runtime download",
        );
        write(
            &root,
            r"Launcher\cache\plans\patch-44.1.4.1.json",
            &plan_json(
                "patch:44.1.4.1",
                "44.1.4.1",
                r"bases\230411-111",
                Some(r"patches\completed.7z"),
            ),
        );
        write(
            &root,
            r"Launcher\cache\plans\44.1.4.1.json",
            &plan_json(
                "patch:44.1.4.1",
                "44.1.4.1",
                r"bases\230411-111",
                Some(r"patches\completed.7z"),
            ),
        );
        write(
            &root,
            r"Launcher\cache\plans\steam-unrelated.json",
            &plan_json("steam:unrelated", "28.9.9", r"bases\230411-222", None),
        );
        write(&root, r"Launcher\cache\plans\invalid.json", b"not a plan");
        write(&root, r"Games\existing\Warframe.x64.exe", b"installed game");
        write(
            &root,
            r"OpenWF-Core\ServerData\config.json",
            b"{\"httpPort\":18080}",
        );
        write(&root, r"Mods\library\kept.pluto", b"installed mod");
        (temp, root)
    }

    const CLEANUP_PROTECTED_ROOTS: [&str; 6] = [
        r"Launcher\tools",
        r"Launcher\cache\bootstrapper",
        r"Launcher\cache\runtime-download",
        r"Games",
        r"OpenWF-Core/ServerData",
        r"Mods",
    ];

    fn snapshot_cleanup_protected(root: &Path) -> BTreeMap<String, BTreeMap<String, Vec<u8>>> {
        CLEANUP_PROTECTED_ROOTS
            .iter()
            .map(|relative| ((*relative).to_owned(), snapshot_files(root, relative)))
            .collect()
    }

    fn assert_cleanup_protected_unchanged(
        root: &Path,
        before: &BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    ) {
        assert_eq!(&snapshot_cleanup_protected(root), before);
    }

    const PROTECTED_ROOTS: [&str; 6] = [
        r"Games",
        r"OpenWF-Core\ServerData",
        r"OpenWF-Core\Bootstrapper",
        r"Launcher\runtime",
        r"Launcher\tools",
        r"Launcher\cache\patch-download",
    ];

    fn snapshot_files(root: &Path, relative: &str) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![(root.join(relative), relative.replace('\\', "/"))];
        while let Some((directory, prefix)) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let key = format!("{prefix}/{}", entry.file_name().to_string_lossy());
                if entry.file_type().unwrap().is_dir() {
                    pending.push((path, key));
                } else {
                    files.insert(key, fs::read(path).unwrap());
                }
            }
        }
        files
    }

    fn snapshot_protected(root: &Path) -> BTreeMap<String, BTreeMap<String, Vec<u8>>> {
        PROTECTED_ROOTS
            .iter()
            .map(|relative| ((*relative).to_owned(), snapshot_files(root, relative)))
            .collect()
    }

    fn assert_protected_unchanged(
        root: &Path,
        before: &BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    ) {
        for relative in PROTECTED_ROOTS {
            assert!(
                root.join(relative).is_dir(),
                "{relative} must remain a folder"
            );
        }
        assert_eq!(&snapshot_protected(root), before);
    }

    #[test]
    fn storage_status_sums_base_work_patch_and_wim_roots_only() {
        let (_temp, root) = fixture();
        let before = snapshot_protected(&root);
        let (bases, patches) = cache_storage_usage(&root).unwrap();
        assert_eq!(
            bases.bytes,
            (BASE_ONE.len() + BASE_TWO.len() + MANGO_CHUNK.len()) as u64
        );
        assert_eq!(bases.items, 3);
        assert_eq!(
            patches.bytes,
            (PATCH_ONE.len() + PATCH_TWO.len() + WIM_CACHE.len()) as u64
        );
        assert_eq!(patches.items, 3);
        assert_protected_unchanged(&root, &before);
        // Read-only status also keeps every download-cache root untouched.
        assert!(
            root.join(r"Launcher\cache\bases\230411-111\base.bin")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\230411\chunk.bin")
                .is_file()
        );
        assert!(root.join(r"Launcher\cache\patches\44.1.x.7z").is_file());
        assert!(root.join(r"Launcher\cache\wim-cache\source.wim").is_file());
    }

    #[test]
    fn clear_bases_removes_only_base_work_and_plans_referencing_them() {
        let (_temp, root) = fixture();
        let before = snapshot_protected(&root);
        let receipt = clear_download_cache_blocking(&root, CacheScope::Bases).unwrap();
        assert_eq!(receipt.scope, "bases");
        assert_eq!(
            receipt.cleared_bytes,
            (BASE_ONE.len() + BASE_TWO.len() + MANGO_CHUNK.len()) as u64
        );
        assert_eq!(receipt.cleared_items, 3);
        assert!(!root.join(r"Launcher\cache\bases").exists());
        assert!(!root.join(r"Launcher\cache\mango-work").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\44.1.x.7z")).unwrap(),
            PATCH_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\44.2.x.7z")).unwrap(),
            PATCH_TWO
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\wim-cache\source.wim")).unwrap(),
            WIM_CACHE
        );
        // Both valid plans reference the cleared base cache. Invalid JSON stays.
        assert!(!root.join(r"Launcher\cache\plans\steam-plan.json").exists());
        assert!(!root.join(r"Launcher\cache\plans\patch-plan.json").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\plans\invalid.json")).unwrap(),
            b"not a plan"
        );
        assert_protected_unchanged(&root, &before);
        let (bases, patches) = cache_storage_usage(&root).unwrap();
        assert_eq!(bases, Default::default());
        assert_eq!(patches.items, 3);
    }

    #[test]
    fn clear_patches_removes_only_patch_wim_cache_and_dependent_plans() {
        let (_temp, root) = fixture();
        let before = snapshot_protected(&root);
        let receipt = clear_download_cache_blocking(&root, CacheScope::Patches).unwrap();
        assert_eq!(receipt.scope, "patches");
        assert_eq!(
            receipt.cleared_bytes,
            (PATCH_ONE.len() + PATCH_TWO.len() + WIM_CACHE.len()) as u64
        );
        assert_eq!(receipt.cleared_items, 3);
        assert!(!root.join(r"Launcher\cache\patches").exists());
        assert!(!root.join(r"Launcher\cache\wim-cache").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-111\base.bin")).unwrap(),
            BASE_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-222\base.bin")).unwrap(),
            BASE_TWO
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\230411\chunk.bin")).unwrap(),
            MANGO_CHUNK
        );
        // The Steam plan still has its base; only the patch-dependent plan goes.
        assert!(root.join(r"Launcher\cache\plans\steam-plan.json").is_file());
        assert!(!root.join(r"Launcher\cache\plans\patch-plan.json").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\plans\invalid.json")).unwrap(),
            b"not a plan"
        );
        assert_protected_unchanged(&root, &before);
        let (bases, patches) = cache_storage_usage(&root).unwrap();
        assert_eq!(bases.items, 3);
        assert_eq!(patches, Default::default());
    }

    #[test]
    fn clear_all_removes_four_download_roots_and_every_dependent_plan() {
        let (_temp, root) = fixture();
        let before = snapshot_protected(&root);
        let receipt = clear_download_cache_blocking(&root, CacheScope::All).unwrap();
        assert_eq!(receipt.scope, "all");
        assert_eq!(
            receipt.cleared_bytes,
            (BASE_ONE.len()
                + BASE_TWO.len()
                + MANGO_CHUNK.len()
                + PATCH_ONE.len()
                + PATCH_TWO.len()
                + WIM_CACHE.len()) as u64
        );
        assert_eq!(receipt.cleared_items, 6);
        for relative in [
            r"Launcher\cache\bases",
            r"Launcher\cache\mango-work",
            r"Launcher\cache\patches",
            r"Launcher\cache\wim-cache",
        ] {
            assert!(!root.join(relative).exists(), "{relative}");
        }
        assert!(!root.join(r"Launcher\cache\plans\steam-plan.json").exists());
        assert!(!root.join(r"Launcher\cache\plans\patch-plan.json").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\plans\invalid.json")).unwrap(),
            b"not a plan"
        );
        assert_protected_unchanged(&root, &before);
        let (bases, patches) = cache_storage_usage(&root).unwrap();
        assert_eq!(bases, Default::default());
        assert_eq!(patches, Default::default());
    }

    #[test]
    fn active_jobs_and_sessions_are_refused_until_they_stop() {
        let jobs = JobManager::new();
        ensure_cache_clear_allowed(false, false).expect("idle");
        let job = jobs.create("prepare", "44.1.4.1");
        let job_error = ensure_cache_clear_allowed(jobs.has_active(), false).unwrap_err();
        assert_eq!(job_error.code, "cache_clear_busy");
        assert!(job_error.message.contains("job"));
        let session_error = ensure_cache_clear_allowed(false, true).unwrap_err();
        assert_eq!(session_error.code, "cache_clear_busy");
        assert!(session_error.message.contains("session"));
        job.fail(JobError {
            code: "test".to_owned(),
            message: "finished".to_owned(),
            detail: None,
            retryable: false,
        });
        ensure_cache_clear_allowed(jobs.has_active(), false).expect("idle again");
    }

    #[test]
    fn post_install_cleanup_removes_only_the_completed_build_downloads_and_plans() {
        let (_temp, root) = cleanup_fixture();
        let protected = snapshot_cleanup_protected(&root);
        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();
        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: false,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert!(!root.join(r"Launcher\cache\bases\230411-111").exists());
        assert!(!root.join(r"Launcher\cache\patches\completed.7z").exists());
        assert!(
            !root
                .join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                .exists()
        );
        assert!(!root.join(r"Launcher\cache\plans\44.1.4.1.json").exists());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-222\base.bin")).unwrap(),
            BASE_TWO
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\unrelated.7z")).unwrap(),
            PATCH_TWO
        );
        assert!(
            root.join(r"Launcher\cache\plans\steam-unrelated.json")
                .is_file()
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\230411_111.json")).unwrap(),
            b"mango manifest metadata"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\plans\invalid.json")).unwrap(),
            b"not a plan"
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn post_install_cleanup_preserves_inputs_referenced_by_any_other_valid_plan() {
        let (_temp, root) = cleanup_fixture();
        let protected = snapshot_cleanup_protected(&root);
        write(
            &root,
            r"Launcher\cache\plans\pending-base.json",
            &plan_json("steam:pending-base", "28.9.9", r".\BASES/230411-111/", None),
        );
        write(
            &root,
            r"Launcher\cache\plans\pending-patch.json",
            &plan_json(
                "patch:pending-patch",
                "44.2.0",
                r"bases\230411-222",
                Some(r"PATCHES/Completed.7Z"),
            ),
        );
        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();
        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: false,
                removed_patch: false,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: false,
                preserved_base: true,
                preserved_patch: true,
                preserved_wim: false,
            }
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-111\base.bin")).unwrap(),
            BASE_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\completed.7z")).unwrap(),
            PATCH_ONE
        );
        assert!(
            !root
                .join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                .exists()
        );
        assert!(!root.join(r"Launcher\cache\plans\44.1.4.1.json").exists());
        assert!(
            root.join(r"Launcher\cache\plans\pending-base.json")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\plans\pending-patch.json")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\230411_111.json")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\230411_111.manifest")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\depot\230411\key")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn post_install_cleanup_removes_mango_work_when_no_other_valid_plans_remain() {
        let (_temp, root) = cleanup_fixture();
        fs::remove_file(root.join(r"Launcher\cache\plans\steam-unrelated.json")).unwrap();
        fs::remove_dir_all(root.join(r"Launcher\cache\bases\230411-222")).unwrap();
        let protected = snapshot_cleanup_protected(&root);
        let (bases_before, _) = cache_storage_usage(&root).unwrap();
        assert!(bases_before.bytes > 0);
        assert!(bases_before.items >= 4);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: true,
                removed_mango_metadata: false,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert!(!root.join(r"Launcher\cache\bases\230411-111").exists());
        assert!(!root.join(r"Launcher\cache\patches\completed.7z").exists());
        assert!(!root.join(r"Launcher\cache\mango-work").exists());
        // Invalid JSON is not a valid pending plan and is never deleted.
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\plans\invalid.json")).unwrap(),
            b"not a plan"
        );
        assert_cleanup_protected_unchanged(&root, &protected);
        let (bases_after, patches_after) = cache_storage_usage(&root).unwrap();
        assert_eq!(bases_after, Default::default());
        assert_eq!(patches_after.bytes, PATCH_TWO.len() as u64);
        assert_eq!(patches_after.items, 1);
    }

    #[test]
    fn post_install_cleanup_preserves_mango_work_while_another_valid_plan_remains() {
        let (_temp, root) = cleanup_fixture();
        let protected = snapshot_cleanup_protected(&root);
        let mango_before = snapshot_files(&root, r"Launcher\cache\mango-work");
        assert!(
            root.join(r"Launcher\cache\plans\steam-unrelated.json")
                .is_file()
        );

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: false,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert_eq!(
            snapshot_files(&root, r"Launcher\cache\mango-work"),
            mango_before
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\230411_111.json")).unwrap(),
            b"mango manifest metadata"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\230411_111.manifest")).unwrap(),
            b"mango manifest copy"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\depot\230411\key")).unwrap(),
            b"mango depot key"
        );
        assert!(
            root.join(r"Launcher\cache\plans\steam-unrelated.json")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    fn rewrite_completed_plans_with_wim(root: &Path, cached_wim_container: &str) {
        for plan_file in ["patch-44.1.4.1.json", "44.1.4.1.json"] {
            write(
                root,
                &format!(r"Launcher\cache\plans\{plan_file}"),
                &plan_json_with_wim(
                    "patch:44.1.4.1",
                    "44.1.4.1",
                    r"bases\230411-111",
                    Some(r"patches\completed.7z"),
                    cached_wim_container,
                ),
            );
        }
    }

    #[test]
    fn keep_download_cache_preserves_cached_wim_container_and_all_other_inputs() {
        let (_temp, root) = cleanup_fixture();
        write(&root, r"Launcher\cache\wim-cache\owned.wim", WIM_CACHE);
        rewrite_completed_plans_with_wim(&root, r"wim-cache\owned.wim");
        let protected = snapshot_cleanup_protected(&root);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", true).unwrap();

        assert_eq!(cleanup, InstalledBuildCacheCleanup::default());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\wim-cache\owned.wim")).unwrap(),
            WIM_CACHE
        );
        assert!(
            root.join(r"Launcher\cache\bases\230411-111\base.bin")
                .is_file()
        );
        assert!(root.join(r"Launcher\cache\patches\completed.7z").is_file());
        assert!(
            root.join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                .is_file()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\230411_111.json")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn unshared_cached_wim_container_is_removed_with_completed_build_cache() {
        let (_temp, root) = cleanup_fixture();
        let owned_wim = root.join(r"Launcher\cache\wim-cache\owned.wim");
        write(&root, r"Launcher\cache\wim-cache\owned.wim", WIM_CACHE);
        rewrite_completed_plans_with_wim(&root, r"wim-cache\owned.wim");
        let protected = snapshot_cleanup_protected(&root);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: true,
                removed_mango_work: false,
                removed_mango_metadata: false,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert!(!owned_wim.exists());
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn cached_wim_container_referenced_by_another_valid_plan_is_preserved() {
        let (_temp, root) = cleanup_fixture();
        let shared_wim = root.join(r"Launcher\cache\wim-cache\shared.wim");
        write(&root, r"Launcher\cache\wim-cache\shared.wim", WIM_CACHE);
        rewrite_completed_plans_with_wim(&root, r"wim-cache\shared.wim");
        write(
            &root,
            r"Launcher\cache\plans\pending-wim.json",
            &plan_json_with_wim(
                "patch:44.2.0",
                "44.2.0",
                r"bases\230411-222",
                Some(r"patches\unrelated.7z"),
                r"WIM-CACHE/Shared.WIM",
            ),
        );
        let protected = snapshot_cleanup_protected(&root);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: false,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: true,
            }
        );
        assert_eq!(fs::read(&shared_wim).unwrap(), WIM_CACHE);
        assert!(
            root.join(r"Launcher\cache\plans\pending-wim.json")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn paused_prepare_chunks_in_mango_work_are_preserved_when_another_build_installs() {
        let (_temp, root) = cleanup_fixture();
        fs::remove_file(root.join(r"Launcher\cache\plans\steam-unrelated.json")).unwrap();
        fs::remove_dir_all(root.join(r"Launcher\cache\bases\230411-222")).unwrap();
        write(
            &root,
            r"Launcher\cache\mango-work\230411_222.json",
            b"paused prepare manifest metadata",
        );
        let paused_chunk = root.join(r"Launcher\cache\mango-work\depot\230411\chunk\aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fs::create_dir_all(paused_chunk.parent().unwrap()).unwrap();
        fs::write(&paused_chunk, b"paused prepare raw chunk").unwrap();
        let protected = snapshot_cleanup_protected(&root);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: true,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert!(
            !root
                .join(r"Launcher\cache\mango-work\230411_111.json")
                .exists()
        );
        assert!(
            !root
                .join(r"Launcher\cache\mango-work\230411_111.manifest")
                .exists()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\230411_222.json")
                .is_file()
        );
        assert_eq!(
            fs::read(&paused_chunk).unwrap(),
            b"paused prepare raw chunk"
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\depot\230411\key")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn incomplete_base_folder_preserves_mango_work_when_no_other_plans_remain() {
        let (_temp, root) = cleanup_fixture();
        fs::remove_file(root.join(r"Launcher\cache\plans\steam-unrelated.json")).unwrap();
        let incomplete_base = root.join(r"Launcher\cache\bases\230411-222\base.bin");
        let protected = snapshot_cleanup_protected(&root);

        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();

        assert_eq!(
            cleanup,
            InstalledBuildCacheCleanup {
                removed_plans: 2,
                removed_base: true,
                removed_patch: true,
                removed_wim: false,
                removed_mango_work: false,
                removed_mango_metadata: true,
                preserved_base: false,
                preserved_patch: false,
                preserved_wim: false,
            }
        );
        assert_eq!(fs::read(&incomplete_base).unwrap(), BASE_TWO);
        assert!(
            !root
                .join(r"Launcher\cache\mango-work\230411_111.json")
                .exists()
        );
        assert!(
            root.join(r"Launcher\cache\mango-work\depot\230411\key")
                .is_file()
        );
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[test]
    fn post_install_cleanup_refuses_inputs_outside_bases_and_patches() {
        let cases = [
            ("base in tools", r"tools\7z", None),
            ("base is category root", r"bases", None),
            (
                "base parent traversal",
                r"bases\230411-111\..\230411-222",
                None,
            ),
            ("absolute base", r"C:\outside\cache", None),
            (
                "patch outside patches",
                r"bases\230411-111",
                Some(r"tools\7z\7z.exe"),
            ),
            (
                "patch is category root",
                r"bases\230411-111",
                Some(r"patches"),
            ),
            (
                "patch parent traversal",
                r"bases\230411-111",
                Some(r"patches\..\tools\7z\7z.exe"),
            ),
            (
                "patch in legacy download path",
                r"bases\230411-111",
                Some(r"patch-download\legacy.7z"),
            ),
        ];
        for (label, base_directory, patch_archive) in cases {
            let (_temp, root) = cleanup_fixture();
            let protected = snapshot_cleanup_protected(&root);
            write(
                &root,
                r"Launcher\cache\plans\patch-44.1.4.1.json",
                &plan_json("patch:44.1.4.1", "44.1.4.1", base_directory, patch_archive),
            );
            let error = cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false)
                .expect_err(label);
            assert_eq!(error.code, "cache_cleanup_outside_scope", "{label}");
            assert!(
                root.join(r"Launcher\cache\bases\230411-111\base.bin")
                    .is_file()
            );
            assert!(root.join(r"Launcher\cache\patches\completed.7z").is_file());
            // Scope validation happens before any completed plan is removed.
            assert!(
                root.join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                    .is_file()
            );
            assert!(root.join(r"Launcher\cache\plans\44.1.4.1.json").is_file());
            assert_cleanup_protected_unchanged(&root, &protected);
        }
    }

    #[test]
    fn legacy_version_named_plan_for_another_catalog_is_not_removed() {
        let (_temp, root) = cleanup_fixture();
        fs::remove_file(root.join(r"Launcher\cache\plans\patch-44.1.4.1.json")).unwrap();
        write(
            &root,
            r"Launcher\cache\plans\44.1.4.1.json",
            &plan_json("steam:other", "44.1.4.1", r"bases\230411-222", None),
        );
        let protected = snapshot_cleanup_protected(&root);
        let cleanup =
            cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false).unwrap();
        assert_eq!(cleanup, InstalledBuildCacheCleanup::default());
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-111\base.bin")).unwrap(),
            BASE_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\completed.7z")).unwrap(),
            PATCH_ONE
        );
        assert!(root.join(r"Launcher\cache\plans\44.1.4.1.json").is_file());
        assert_cleanup_protected_unchanged(&root, &protected);
    }

    #[cfg(windows)]
    #[test]
    fn post_install_cleanup_refuses_a_junction_without_touching_its_target_or_plans() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let (temp, root) = cleanup_fixture();
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside sentinel").unwrap();
        let link = root.join(r"Launcher\cache\bases\linked-outside");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "create junction fixture");
        write(
            &root,
            r"Launcher\cache\plans\patch-44.1.4.1.json",
            &plan_json(
                "patch:44.1.4.1",
                "44.1.4.1",
                r"bases\linked-outside",
                Some(r"patches\completed.7z"),
            ),
        );
        let protected = snapshot_cleanup_protected(&root);

        let error = cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false)
            .expect_err("junction must be refused");
        assert_eq!(error.code, "cache_reparse_point");
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"outside sentinel"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-111\base.bin")).unwrap(),
            BASE_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\patches\completed.7z")).unwrap(),
            PATCH_ONE
        );
        assert!(
            root.join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                .is_file()
        );
        assert!(root.join(r"Launcher\cache\plans\44.1.4.1.json").is_file());
        assert_cleanup_protected_unchanged(&root, &protected);
        fs::remove_dir(&link).unwrap();
        assert!(outside.join("keep.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn post_install_cleanup_refuses_linked_mango_work_before_deleting_anything() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let (temp, root) = cleanup_fixture();
        fs::remove_file(root.join(r"Launcher\cache\plans\steam-unrelated.json")).unwrap();
        fs::remove_dir_all(root.join(r"Launcher\cache\mango-work")).unwrap();
        let outside = temp.path().join("outside-mango");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside mango sentinel").unwrap();
        let link = root.join(r"Launcher\cache\mango-work");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "create mango-work junction fixture");
        let protected = snapshot_cleanup_protected(&root);

        let error = cleanup_installed_build_cache(&root, "patch:44.1.4.1", "44.1.4.1", false)
            .expect_err("linked mango-work must be refused");

        assert_eq!(error.code, "cache_reparse_point");
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"outside mango sentinel"
        );
        // The mango-work preflight runs before any completed plan or base/patch
        // deletion, so a refused cleanup leaves the completed inputs untouched.
        assert!(
            root.join(r"Launcher\cache\bases\230411-111\base.bin")
                .is_file()
        );
        assert!(root.join(r"Launcher\cache\patches\completed.7z").is_file());
        assert!(
            root.join(r"Launcher\cache\plans\patch-44.1.4.1.json")
                .is_file()
        );
        assert!(root.join(r"Launcher\cache\plans\44.1.4.1.json").is_file());
        assert_cleanup_protected_unchanged(&root, &protected);
        fs::remove_dir(&link).unwrap();
        assert!(outside.join("keep.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn status_and_clear_refuse_a_junction_without_touching_its_target() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let (_temp, root) = fixture();
        let outside = _temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside sentinel").unwrap();
        let link = root.join(r"Launcher\cache\bases\linked-outside");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "create junction fixture");
        let before = snapshot_protected(&root);

        let inspect_error = cache_storage_usage(&root).unwrap_err();
        assert_eq!(inspect_error.code, "cache_reparse_point");
        let clear_error = clear_download_cache_blocking(&root, CacheScope::Bases).unwrap_err();
        assert_eq!(clear_error.code, "cache_reparse_point");
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"outside sentinel"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\230411-111\base.bin")).unwrap(),
            BASE_ONE
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\mango-work\230411\chunk.bin")).unwrap(),
            MANGO_CHUNK
        );
        assert!(root.join(r"Launcher\cache\plans\steam-plan.json").is_file());
        assert!(root.join(r"Launcher\cache\plans\patch-plan.json").is_file());
        assert_protected_unchanged(&root, &before);
        // Remove only the junction itself, never its target, before temp cleanup.
        fs::remove_dir(&link).unwrap();
        assert!(outside.join("keep.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_as_a_cache_category_root_is_refused_before_deletion() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside-patches");
        fs::create_dir_all(root.join("Launcher/cache").join("bases")).unwrap();
        fs::write(root.join(r"Launcher\cache\bases\keep.bin"), b"keep base").unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.7z"), b"outside archive").unwrap();
        let link = root.join(r"Launcher\cache\patches");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "create junction fixture");

        assert_eq!(
            cache_storage_usage(&root).unwrap_err().code,
            "cache_reparse_point"
        );
        assert_eq!(
            clear_download_cache_blocking(&root, CacheScope::Patches)
                .unwrap_err()
                .code,
            "cache_reparse_point"
        );
        assert_eq!(
            fs::read(outside.join("keep.7z")).unwrap(),
            b"outside archive"
        );
        assert_eq!(
            fs::read(root.join(r"Launcher\cache\bases\keep.bin")).unwrap(),
            b"keep base"
        );
        fs::remove_dir(&link).unwrap();
    }
}
