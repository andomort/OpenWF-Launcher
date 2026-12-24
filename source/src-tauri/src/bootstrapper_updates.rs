//! Dynamic OpenWF Bootstrapper + hotfix metadata, cache and instance sync.
//!
//! The only upstream schema is `version`, `sha256`, `hotfix`, and
//! `hotfix_sha256` at the top of the official drop-in `meta` document. The
//! official updater script establishes the artifact URLs used below.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};

use crate::download::{DownloadRequest, download};
use crate::file_ops::{atomic_write, replace_file};
use crate::installed_manifest::{load_manifest, update_bootstrapper_record, update_hotfix_record};
use crate::layout::LauncherLayout;
use crate::log_rotation::append_line;
use crate::session_service::validate_instance_id;
use crate::toolchain::{ToolchainPolicy, load_toolchain_policy};
use crate::update_models::UpdateOutcome;

pub const BOOTSTRAPPER_DLL_CACHE_NAME: &str = "dwmapi.dll";
pub const HOTFIX_CACHE_NAME: &str = "Hotfix.owf";
const META_URL: &str = "https://openwf.io/supplementals/client%20drop-in/meta";
const STATE_SCHEMA: u32 = 1;
const META_RESPONSE_LIMIT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootstrapperState {
    pub schema_version: u32,
    pub version: String,
    pub sha256: String,
    #[serde(default)]
    pub hotfix: String,
    #[serde(default)]
    pub hotfix_sha256: String,
    pub updated_at: String,
    #[serde(default)]
    pub last_check: Option<UpdateCheckRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateCheckRecord {
    pub at: String,
    /// upToDate, updated, or offline. The component outcome also distinguishes
    /// skipped and failed local states.
    pub status: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMeta {
    pub version: String,
    pub sha256: String,
    pub hotfix: String,
    pub hotfix_sha256: String,
}

impl RemoteMeta {
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|error| format!("invalid meta JSON: {error}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "meta response is not a JSON object".to_owned())?;
        let text = |name: &str| -> Result<String, String> {
            match object.get(name) {
                Some(serde_json::Value::String(value)) => Ok(value.trim().to_owned()),
                Some(_) => Err(format!("meta.{name} is not a string")),
                None => Err(format!("meta.{name} is missing")),
            }
        };
        let version = text("version")?;
        let sha256 = text("sha256")?.to_ascii_lowercase();
        let hotfix = text("hotfix")?;
        let hotfix_sha256 = text("hotfix_sha256")?.to_ascii_lowercase();
        validate_segment("version", &version)?;
        validate_sha256("meta.sha256", &sha256)?;
        match (hotfix.is_empty(), hotfix_sha256.is_empty()) {
            (true, true) => {}
            (false, false) => {
                validate_segment("hotfix", &hotfix)?;
                validate_sha256("meta.hotfix_sha256", &hotfix_sha256)?;
            }
            _ => {
                return Err(
                    "meta.hotfix and meta.hotfix_sha256 must both be empty or both be present"
                        .to_owned(),
                );
            }
        }
        Ok(Self {
            version,
            sha256,
            hotfix,
            hotfix_sha256,
        })
    }

    fn dll_url(&self) -> Result<String, String> {
        self.artifact_url(None)
    }

    fn hotfix_url(&self) -> Result<Option<String>, String> {
        if self.hotfix.is_empty() {
            return Ok(None);
        }
        self.artifact_url(Some("Hotfix.owf")).map(Some)
    }

    fn artifact_url(&self, file_name: Option<&str>) -> Result<String, String> {
        let mut url = Url::parse("https://openwf.io/").map_err(|error| error.to_string())?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| "cannot build Bootstrapper URL".to_owned())?;
            segments
                .pop_if_empty()
                .push("supplementals")
                .push("client drop-in")
                .push(&self.version);
            match file_name {
                Some("Hotfix.owf") => {
                    segments.push(&self.hotfix).push("Hotfix.owf");
                }
                Some(name) => {
                    segments.push(name);
                }
                None => {
                    segments.push("dwmapi.dll");
                }
            }
        }
        Ok(url.to_string())
    }
}

fn validate_segment(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', ':', '\0', '?', '#', '%', '*', '"', '<', '>', '|'])
        || value.chars().any(char::is_control)
    {
        return Err(format!("meta.{label} is not a safe single URL segment"));
    }
    Ok(())
}

pub(crate) fn validate_sha256(label: &str, value: &str) -> Result<(), String> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{label} must contain 64 hexadecimal characters"));
    }
    Ok(())
}

fn toolchain() -> Result<ToolchainPolicy, String> {
    load_toolchain_policy().map_err(|error| error.to_string())
}

fn cache_directory(root: &Path) -> PathBuf {
    LauncherLayout::new(root).bootstrapper_dir()
}

pub fn state_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).bootstrapper_update_state_file()
}

pub fn cached_dll_path(root: &Path) -> Result<PathBuf, String> {
    let _policy = toolchain()?;
    Ok(LauncherLayout::new(root).bootstrapper_dll())
}

pub fn cached_hotfix_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).bootstrapper_hotfix()
}

fn bundled_version(policy: &ToolchainPolicy) -> Result<String, String> {
    let url = Url::parse(&policy.bootstrapper.url).map_err(|error| error.to_string())?;
    let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
    let version = segments
        .len()
        .checked_sub(2)
        .and_then(|index| segments.get(index))
        .ok_or_else(|| "bundled Bootstrapper URL does not contain a version folder".to_owned())?;
    validate_segment("bundled version", version)?;
    Ok((*version).to_owned())
}

pub fn seed_state() -> Result<BootstrapperState, String> {
    let policy = toolchain()?;
    Ok(BootstrapperState {
        schema_version: STATE_SCHEMA,
        version: bundled_version(&policy)?,
        sha256: policy.bootstrapper.sha256.to_ascii_lowercase(),
        hotfix: String::new(),
        hotfix_sha256: String::new(),
        updated_at: String::new(),
        last_check: None,
    })
}

/// Read the local update state, or seed it in memory from the bundled pin.
/// Seeding alone never writes to disk.
pub fn load_state(root: &Path) -> Result<BootstrapperState, String> {
    let path = state_path(root);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return seed_state(),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let state: BootstrapperState =
        serde_json::from_slice(&bytes).map_err(|error| format!("parse state.json: {error}"))?;
    if state.schema_version != STATE_SCHEMA {
        return Err(format!(
            "unsupported Bootstrapper state schema {}",
            state.schema_version
        ));
    }
    validate_segment("state.version", &state.version)?;
    validate_sha256("state.sha256", &state.sha256)?;
    match (state.hotfix.is_empty(), state.hotfix_sha256.is_empty()) {
        (true, true) => {}
        (false, false) => {
            validate_segment("state.hotfix", &state.hotfix)?;
            validate_sha256("state.hotfixSha256", &state.hotfix_sha256)?;
        }
        _ => return Err("state hotfix name and digest must both be present or absent".to_owned()),
    }
    Ok(state)
}

fn save_state(root: &Path, state: &BootstrapperState) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(state).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    atomic_write(&state_path(root), &bytes)
        .map_err(|error| format!("write Bootstrapper state: {error}"))
}

#[cfg(test)]
pub(crate) fn save_state_for_test(root: &Path, state: &BootstrapperState) -> Result<(), String> {
    save_state(root, state)
}

fn append_update_log(root: &Path, message: &str) {
    let _ = append_line(
        &LauncherLayout::new(root).updater_log_file(),
        &format!("[{}] {message}", Utc::now().to_rfc3339()),
    );
}

fn verify_cached_file(path: &Path, expected_sha: &str) -> Result<u64, String> {
    let actual = crate::runtime_provision::sha256_file(path)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    if !actual.eq_ignore_ascii_case(expected_sha) {
        return Err(format!(
            "{} failed SHA-256 verification (expected {}, got {actual})",
            path.display(),
            expected_sha.to_ascii_lowercase()
        ));
    }
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| error.to_string())
}

/// Return the verified cached DLL size, rejecting a missing or modified cache.
pub fn verified_cached_dll(
    root: &Path,
    state: &BootstrapperState,
) -> Result<(PathBuf, u64), String> {
    let path = cached_dll_path(root)?;
    let size = verify_cached_file(&path, &state.sha256)?;
    Ok((path, size))
}

/// The verified cached Bootstrapper input used by prepare, install, and import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedBootstrapper {
    pub(crate) path: PathBuf,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
}

fn verified_active_cached_dll(root: &Path) -> Result<(BootstrapperState, PathBuf, u64), String> {
    let state = load_state(root)?;
    let (path, size) = verified_cached_dll(root, &state)?;
    Ok((state, path, size))
}

/// Resolve the cached DLL that matches the active update state. Only when the
/// active state and cache do not verify does this fall back to the bundled
/// seed pin (still requiring the cached bytes to match that seed).
pub(crate) fn resolve_cached_bootstrapper(
    root: &Path,
    policy: &ToolchainPolicy,
) -> Result<ResolvedBootstrapper, String> {
    if let Ok((state, path, size)) = verified_active_cached_dll(root) {
        return Ok(ResolvedBootstrapper {
            path,
            size_bytes: size,
            sha256: state.sha256.to_ascii_lowercase(),
        });
    }
    let path = LauncherLayout::new(root).bootstrapper_dll();
    let sha256 = policy.bootstrapper.sha256.to_ascii_lowercase();
    let size = verify_cached_file(&path, &sha256)?;
    if size != policy.bootstrapper.size_bytes {
        return Err(format!(
            "{} has size {size}, expected the bundled seed size {}",
            path.display(),
            policy.bootstrapper.size_bytes
        ));
    }
    Ok(ResolvedBootstrapper {
        path,
        size_bytes: size,
        sha256,
    })
}

/// Return the verified cached active hotfix, if the state publishes one.
pub fn verified_cached_hotfix(
    root: &Path,
    state: &BootstrapperState,
) -> Result<Option<(PathBuf, u64)>, String> {
    if state.hotfix.is_empty() {
        return Ok(None);
    }
    let path = cached_hotfix_path(root);
    let size = verify_cached_file(&path, &state.hotfix_sha256)?;
    Ok(Some((path, size)))
}

fn offline_outcome(root: &Path, message: String) -> UpdateOutcome {
    let warning = format!(
        "OpenWF update check was unavailable: {message}. Existing local files will be used."
    );
    append_update_log(root, &warning);
    let mut state = load_state(root).unwrap_or_else(|_| {
        seed_state().unwrap_or_else(|_| BootstrapperState {
            schema_version: STATE_SCHEMA,
            version: "unknown".to_owned(),
            sha256: "0".repeat(64),
            hotfix: String::new(),
            hotfix_sha256: String::new(),
            updated_at: String::new(),
            last_check: None,
        })
    });
    state.last_check = Some(UpdateCheckRecord {
        at: Utc::now().to_rfc3339(),
        status: "offline".to_owned(),
        message: warning.clone(),
    });
    let _ = save_state(root, &state);
    UpdateOutcome {
        component: "bootstrapper",
        status: "offline",
        version: Some(state.version),
        updated: false,
        message: warning.clone(),
        warnings: vec![warning],
    }
}

async fn fetch_meta() -> Result<RemoteMeta, String> {
    let client = Client::builder()
        .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(META_URL)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let mut response = response;
    let bytes = crate::http_limits::read_response_bytes(&mut response, META_RESPONSE_LIMIT_BYTES)
        .await
        .map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("meta endpoint answered HTTP {}", status.as_u16()));
    }
    RemoteMeta::parse(&bytes)
}

async fn download_file(url: &str, destination: &Path, sha256: &str) -> Result<u64, String> {
    let summary = download(
        &DownloadRequest {
            url: url.to_owned(),
            destination: destination.to_owned(),
            expected_size: None,
            expected_sha256: Some(sha256.to_owned()),
        },
        None,
        |_| {},
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(summary.bytes)
}

#[derive(Debug)]
struct CacheBackup {
    directory: PathBuf,
    dll_target: PathBuf,
    hotfix_target: PathBuf,
    dll: Option<(PathBuf, PathBuf)>,
    hotfix: Option<(PathBuf, PathBuf)>,
}

impl CacheBackup {
    fn restore(&self) {
        if let Some((original, backup)) = &self.dll {
            let _ = fs::copy(backup, original);
        } else {
            let _ = fs::remove_file(&self.dll_target);
        }
        if let Some((original, backup)) = &self.hotfix {
            let _ = fs::copy(backup, original);
        } else {
            let _ = fs::remove_file(&self.hotfix_target);
        }
    }
}

fn backup_cache_files(root: &Path, directory: &Path) -> Result<CacheBackup, String> {
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let dll_target = cached_dll_path(root)?;
    let hotfix_target = cached_hotfix_path(root);
    let mut backup = CacheBackup {
        directory: directory.to_path_buf(),
        dll_target: dll_target.clone(),
        hotfix_target: hotfix_target.clone(),
        dll: None,
        hotfix: None,
    };
    if dll_target.is_file() {
        let copy = directory.join(BOOTSTRAPPER_DLL_CACHE_NAME);
        fs::copy(&dll_target, &copy).map_err(|error| format!("back up cached DLL: {error}"))?;
        backup.dll = Some((dll_target, copy));
    }
    if hotfix_target.is_file() {
        let copy = directory.join(HOTFIX_CACHE_NAME);
        fs::copy(&hotfix_target, &copy)
            .map_err(|error| format!("back up cached hotfix: {error}"))?;
        backup.hotfix = Some((hotfix_target, copy));
    }
    Ok(backup)
}

/// Install already-downloaded, digest-checked files into the cache. The old
/// DLL and hotfix are copied to `backups/<stamp>` first. A failure while
/// swapping restores those bytes and leaves the prior state untouched.
fn install_staged_cache(
    root: &Path,
    staged: &Path,
    previous: &BootstrapperState,
    remote: &RemoteMeta,
    stamp: &str,
) -> Result<BootstrapperState, String> {
    let cache = cache_directory(root);
    let digits: String = stamp.chars().filter(char::is_ascii_digit).collect();
    let backup_directory = cache.join("backups").join(if digits.is_empty() {
        "backup".to_owned()
    } else {
        digits
    });
    let backup = backup_cache_files(root, &backup_directory)?;
    let target_dll = cached_dll_path(root)?;
    let target_hotfix = cached_hotfix_path(root);
    let staged_dll = staged.join(BOOTSTRAPPER_DLL_CACHE_NAME);
    let staged_hotfix = staged.join(HOTFIX_CACHE_NAME);
    let dll_changed = previous.sha256 != remote.sha256
        || verify_cached_file(&target_dll, &remote.sha256).is_err();
    let hotfix_changed = if remote.hotfix.is_empty() {
        target_hotfix.exists()
    } else {
        previous.hotfix != remote.hotfix
            || previous.hotfix_sha256 != remote.hotfix_sha256
            || verify_cached_file(&target_hotfix, &remote.hotfix_sha256).is_err()
    };
    let apply = (|| -> Result<(), String> {
        if dll_changed {
            verify_cached_file(&staged_dll, &remote.sha256)?;
            replace_file(&staged_dll, &target_dll)
                .map_err(|error| format!("activate cached Bootstrapper DLL: {error}"))?;
            verify_cached_file(&target_dll, &remote.sha256)?;
        }
        if !remote.hotfix.is_empty() && hotfix_changed {
            verify_cached_file(&staged_hotfix, &remote.hotfix_sha256)?;
            replace_file(&staged_hotfix, &target_hotfix)
                .map_err(|error| format!("activate cached Hotfix.owf: {error}"))?;
            verify_cached_file(&target_hotfix, &remote.hotfix_sha256)?;
        } else if remote.hotfix.is_empty() && target_hotfix.exists() {
            fs::remove_file(&target_hotfix)
                .map_err(|error| format!("remove stale cached Hotfix.owf: {error}"))?;
        }
        Ok(())
    })();
    if let Err(error) = apply {
        backup.restore();
        return Err(format!(
            "{error}; previous cache files were restored from {}",
            backup.directory.display()
        ));
    }
    let next = BootstrapperState {
        schema_version: STATE_SCHEMA,
        version: remote.version.clone(),
        sha256: remote.sha256.clone(),
        hotfix: remote.hotfix.clone(),
        hotfix_sha256: remote.hotfix_sha256.clone(),
        updated_at: Utc::now().to_rfc3339(),
        last_check: Some(UpdateCheckRecord {
            at: Utc::now().to_rfc3339(),
            status: "updated".to_owned(),
            message: if remote.hotfix.is_empty() {
                format!(
                    "OpenWF Bootstrapper {} is active; no hotfix is published.",
                    remote.version
                )
            } else {
                format!(
                    "OpenWF Bootstrapper {} with {} is active.",
                    remote.version, remote.hotfix
                )
            },
        }),
    };
    if let Err(error) = save_state(root, &next) {
        backup.restore();
        return Err(format!(
            "save Bootstrapper state: {error}; previous cache files were restored from {}",
            backup.directory.display()
        ));
    }
    match fs::symlink_metadata(&backup.directory) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(&backup.directory, &metadata) =>
        {
            if let Err(error) = fs::remove_dir_all(&backup.directory) {
                let detail = error.to_string();
                crate::launcher_log::record_process(
                    "WARN",
                    "bootstrapper.backup_cleanup_failed",
                    &[
                        ("path", backup.directory.to_string_lossy().as_ref()),
                        ("error", detail.as_str()),
                    ],
                );
            }
        }
        Ok(_) => crate::launcher_log::record_process(
            "WARN",
            "bootstrapper.backup_cleanup_skipped",
            &[("path", backup.directory.to_string_lossy().as_ref())],
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "bootstrapper.backup_cleanup_failed",
                &[
                    ("path", backup.directory.to_string_lossy().as_ref()),
                    ("error", detail.as_str()),
                ],
            );
        }
    }
    Ok(next)
}

/// Check metadata, download only changed artifacts into staging, and activate
/// them with rollback. Network failures are warnings, never launch blockers.
pub async fn update_bootstrapper(root: &Path) -> UpdateOutcome {
    let remote = match fetch_meta().await {
        Ok(remote) => remote,
        Err(error) => return offline_outcome(root, error),
    };
    let previous = match load_state(root) {
        Ok(state) => state,
        Err(error) => {
            return offline_outcome(
                root,
                format!("local Bootstrapper state is unreadable: {error}"),
            );
        }
    };
    let cache = cache_directory(root);
    let stamp = format!("{}-{}", Utc::now().timestamp_millis(), std::process::id());
    let staged = cache.join(format!(".staging-{stamp}"));
    if let Err(error) = fs::create_dir_all(&staged) {
        let warning = format!("could not create Bootstrapper staging: {error}");
        append_update_log(root, &warning);
        return UpdateOutcome {
            component: "bootstrapper",
            status: "failed",
            version: Some(previous.version.clone()),
            updated: false,
            message: format!("{warning}; existing local files will be used."),
            warnings: vec![warning],
        };
    }
    let target_dll = cached_dll_path(root).unwrap_or_default();
    let need_dll = previous.sha256 != remote.sha256
        || verify_cached_file(&target_dll, &remote.sha256).is_err();
    let target_hotfix = cached_hotfix_path(root);
    let need_hotfix = !remote.hotfix.is_empty()
        && (previous.hotfix != remote.hotfix
            || previous.hotfix_sha256 != remote.hotfix_sha256
            || verify_cached_file(&target_hotfix, &remote.hotfix_sha256).is_err());
    let download_result: Result<(), String> = async {
        if need_dll {
            let url = remote.dll_url()?;
            download_file(
                &url,
                &staged.join(BOOTSTRAPPER_DLL_CACHE_NAME),
                &remote.sha256,
            )
            .await?;
        }
        if need_hotfix {
            let url = remote
                .hotfix_url()?
                .ok_or_else(|| "active hotfix has no URL".to_owned())?;
            download_file(&url, &staged.join(HOTFIX_CACHE_NAME), &remote.hotfix_sha256).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = download_result {
        let _ = fs::remove_dir_all(&staged);
        return offline_outcome(root, error);
    }
    let unchanged = previous.version == remote.version
        && previous.sha256 == remote.sha256
        && previous.hotfix == remote.hotfix
        && previous.hotfix_sha256 == remote.hotfix_sha256
        && verify_cached_file(&target_dll, &remote.sha256).is_ok()
        && if remote.hotfix.is_empty() {
            !target_hotfix.exists()
        } else {
            verify_cached_file(&target_hotfix, &remote.hotfix_sha256).is_ok()
        };
    if unchanged {
        let mut state = previous.clone();
        state.last_check = Some(UpdateCheckRecord {
            at: Utc::now().to_rfc3339(),
            status: "upToDate".to_owned(),
            message: format!("OpenWF Bootstrapper {} is up to date.", state.version),
        });
        let _ = save_state(root, &state);
        let _ = fs::remove_dir_all(&staged);
        UpdateOutcome {
            component: "bootstrapper",
            status: "upToDate",
            version: Some(state.version.clone()),
            updated: false,
            message: format!("OpenWF Bootstrapper {} is up to date.", state.version),
            warnings: Vec::new(),
        }
    } else {
        // A cleared meta.hotfix is itself a state transition even when no
        // artifact is downloaded; stale cache files are removed below.
        match install_staged_cache(root, &staged, &previous, &remote, &stamp) {
            Ok(state) => {
                let _ = fs::remove_dir_all(&staged);
                let message = state
                    .last_check
                    .as_ref()
                    .map(|check| check.message.clone())
                    .unwrap_or_else(|| "Bootstrapper cache updated.".to_owned());
                UpdateOutcome {
                    component: "bootstrapper",
                    status: "updated",
                    version: Some(state.version.clone()),
                    updated: true,
                    message,
                    warnings: Vec::new(),
                }
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&staged);
                let warning = format!("Bootstrapper update was not activated: {error}");
                append_update_log(root, &warning);
                UpdateOutcome {
                    component: "bootstrapper",
                    status: "failed",
                    version: Some(previous.version.clone()),
                    updated: false,
                    message: format!("{warning}; existing local files will be used."),
                    warnings: vec![warning],
                }
            }
        }
    }
}

fn inspect_existing_normal_directory(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(format!(
            "{label} is not a normal directory; refusing to deploy Bootstrapper files: {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("inspect {label} {}: {error}", path.display())),
    }
}

fn inspect_existing_regular_file(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(true)
        }
        Ok(_) => Err(format!(
            "{label} is not a normal file; refusing to read or write it: {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("inspect {label} {}: {error}", path.display())),
    }
}

fn validate_existing_ancestor_directories(path: &Path, label: &str) -> Result<(), String> {
    let mut current = Some(path);
    while let Some(directory) = current {
        match fs::symlink_metadata(directory) {
            Ok(metadata)
                if metadata.file_type().is_dir()
                    && !crate::file_ops::is_forbidden_link_reparse(directory, &metadata) => {}
            Ok(_) => {
                return Err(format!(
                    "{label} path component is not a normal directory: {}",
                    directory.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "inspect {label} path component {}: {error}",
                    directory.display()
                ));
            }
        }
        current = directory.parent();
    }
    Ok(())
}

pub(crate) fn deploy_verified_file(
    source: &Path,
    target: &Path,
    expected_sha: &str,
) -> Result<u64, String> {
    if !inspect_existing_regular_file(source, "verified source file")? {
        return Err(format!(
            "verified source file is missing: {}",
            source.display()
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| format!("target {} has no parent folder", target.display()))?;
    validate_existing_ancestor_directories(parent, "deployment target")?;
    let _ = inspect_existing_regular_file(target, "deployment target")?;
    let size = verify_cached_file(source, expected_sha)?;
    if verify_cached_file(target, expected_sha).is_ok() {
        return Ok(size);
    }
    fs::create_dir_all(parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    if !inspect_existing_normal_directory(parent, "deployment target parent")? {
        return Err(format!(
            "deployment target parent disappeared: {}",
            parent.display()
        ));
    }
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("openwf-file");
    let temporary = parent.join(format!(".{name}.openwf-sync"));
    let _ = inspect_existing_regular_file(&temporary, "temporary sync file")?;
    let _ = inspect_existing_regular_file(target, "deployment target")?;
    let staged = (|| -> Result<(), String> {
        fs::copy(source, &temporary)
            .map_err(|error| format!("stage {}: {error}", target.display()))?;
        verify_cached_file(&temporary, expected_sha)?;
        replace_file(&temporary, target)
            .map_err(|error| format!("activate {}: {error}", target.display()))?;
        verify_cached_file(target, expected_sha)?;
        Ok(())
    })();
    if staged.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    staged?;
    Ok(size)
}

/// Sync one installed build from the verified cached state and update only the
/// managed Bootstrapper/hotfix records in its integrity manifest.
pub fn sync_bootstrapper_to_instance(
    root: &Path,
    instance: &Path,
    state: &BootstrapperState,
) -> Result<Vec<String>, String> {
    let layout = LauncherLayout::new(root);
    let games = layout.games_dir();
    if !inspect_existing_normal_directory(&games, "Games")? {
        return Err("Games folder is missing; Bootstrapper sync was skipped.".to_owned());
    }
    if instance.parent() != Some(games.as_path()) {
        return Err(format!(
            "installed build path {} is not a direct child of Games",
            instance.display()
        ));
    }
    if !inspect_existing_normal_directory(instance, "installed build folder")? {
        return Err(format!(
            "installed build folder is missing: {}",
            instance.display()
        ));
    }
    let manifest = load_manifest(instance).map_err(|error| error.to_string())?;
    if crate::user_install_import::special_runtime_for(
        &manifest.catalog_id,
        &manifest.target_version,
    )?
    .is_some()
    {
        // 32-Bitstrapper 0.2.0 is pinned for the one verified 32-bit build.
        // Never overwrite its version.dll/ASI pair with the modern Bootstrapper.
        return Ok(Vec::new());
    }
    let Some(dll_name) = manifest.bootstrapper_dll.as_deref() else {
        // This historical row is launched with -webserver and has no DLL or
        // Bootstrapper hotfix to synchronize.
        return Ok(Vec::new());
    };
    let (cached_dll, _) = verified_cached_dll(root, state)?;
    let target_dll = instance.join(dll_name);
    let _ = inspect_existing_regular_file(&target_dll, "installed Bootstrapper DLL")?;
    let openwf = instance.join("OpenWF");
    let openwf_exists = inspect_existing_normal_directory(&openwf, "OpenWF folder")?;
    let target_hotfix = openwf.join(HOTFIX_CACHE_NAME);
    let hotfix_exists = if openwf_exists {
        inspect_existing_regular_file(&target_hotfix, "OpenWF Hotfix.owf")?
    } else {
        false
    };
    let mut changes = Vec::new();
    if verify_cached_file(&target_dll, &state.sha256).is_err() {
        deploy_verified_file(&cached_dll, &target_dll, &state.sha256)?;
        changes.push(format!("{dll_name} updated"));
    }
    update_bootstrapper_record(
        instance,
        dll_name,
        fs::metadata(&cached_dll)
            .map_err(|error| error.to_string())?
            .len(),
        &state.sha256,
    )?;

    if state.hotfix.is_empty() {
        if hotfix_exists {
            fs::remove_file(&target_hotfix)
                .map_err(|error| format!("remove {}: {error}", target_hotfix.display()))?;
            changes.push("stale OpenWF/Hotfix.owf removed".to_owned());
        }
        update_hotfix_record(instance, None)?;
    } else {
        let (cached_hotfix, size) = verified_cached_hotfix(root, state)?
            .ok_or_else(|| "active hotfix cache is missing".to_owned())?;
        if deploy_verified_file(&cached_hotfix, &target_hotfix, &state.hotfix_sha256)? != size {
            return Err("cached hotfix size changed during sync".to_owned());
        }
        update_hotfix_record(instance, Some((&state.hotfix_sha256, size)))?;
        changes.push("OpenWF/Hotfix.owf synchronized".to_owned());
    }
    Ok(changes)
}

/// Apply a manual update to all direct installed builds. Broken or missing
/// failures become warnings and never block the others.
pub fn sync_bootstrapper_to_all_installed(
    root: &Path,
    state: &BootstrapperState,
) -> (Vec<String>, Vec<String>) {
    let mut changes = Vec::new();
    let mut warnings = Vec::new();
    let games = LauncherLayout::new(root).games_dir();
    let Ok(entries) = fs::read_dir(&games) else {
        return (changes, warnings);
    };
    let mut ids: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|id| validate_instance_id(id).is_ok())
        .collect();
    ids.sort();
    for id in ids {
        match sync_bootstrapper_to_instance(root, &games.join(&id), state) {
            Ok(items) => {
                for item in items {
                    changes.push(format!("{id}: {item}"));
                }
            }
            Err(error) => warnings.push(format!("{id}: Bootstrapper sync skipped: {error}")),
        }
    }
    (changes, warnings)
}

#[cfg(test)]
mod tests {
    use super::{
        BootstrapperState, RemoteMeta, cached_dll_path, cached_hotfix_path, deploy_verified_file,
        install_staged_cache, offline_outcome, sync_bootstrapper_to_instance,
    };
    use crate::installed_manifest::{
        load_manifest, update_hotfix_record, verify_installed, write_staged_manifest,
    };
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn make_junction(link: &std::path::Path, target: &std::path::Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
    }

    fn state(version: &str, dll: &[u8]) -> BootstrapperState {
        BootstrapperState {
            schema_version: 1,
            version: version.to_owned(),
            sha256: digest(dll),
            hotfix: String::new(),
            hotfix_sha256: String::new(),
            updated_at: "old".to_owned(),
            last_check: None,
        }
    }

    #[test]
    fn meta_schema_accepts_empty_and_published_hotfixes_and_rejects_partial_pins() {
        let empty = RemoteMeta::parse(
            br#"{"version":"0.14.2","sha256":"ab36175f0328c023cf9e6ed6452260fa66c1acf7682c44ba67274ec3792cb11b","hotfix":"","hotfix_sha256":"","manifest":[{"version":"0.10"}]}"#,
        )
        .unwrap();
        assert_eq!(empty.version, "0.14.2");
        assert!(empty.hotfix.is_empty());
        let hot = RemoteMeta::parse(
            format!(
                r#"{{"version":"0.15.0","sha256":"{}","hotfix":"hotfix 2","hotfix_sha256":"{}"}}"#,
                "a".repeat(64),
                "b".repeat(64)
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(hot.hotfix, "hotfix 2");
        assert!(
            hot.hotfix_url()
                .unwrap()
                .unwrap()
                .contains("hotfix%202/Hotfix.owf")
        );
        assert_eq!(
            hot.dll_url().unwrap(),
            "https://openwf.io/supplementals/client%20drop-in/0.15.0/dwmapi.dll"
        );
        assert_eq!(
            hot.hotfix_url().unwrap().unwrap(),
            "https://openwf.io/supplementals/client%20drop-in/0.15.0/hotfix%202/Hotfix.owf"
        );
        assert_eq!(
            empty.dll_url().unwrap(),
            "https://openwf.io/supplementals/client%20drop-in/0.14.2/dwmapi.dll"
        );
        assert!(
            RemoteMeta::parse(
                format!(
                    r#"{{"version":"0.15.0","sha256":"{}","hotfix":"hotfix 2","hotfix_sha256":""}}"#,
                    "a".repeat(64)
                )
                .as_bytes()
            )
            .is_err()
        );
        assert!(
            RemoteMeta::parse(
                format!(
                    r#"{{"version":"../escape","sha256":"{}","hotfix":"","hotfix_sha256":""}}"#,
                    "a".repeat(64)
                )
                .as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn meta_segments_reject_url_delimiters_and_path_or_control_characters() {
        for bad in [
            "",
            ".",
            "..",
            "0.15?x",
            "0.15#x",
            "0.15%2f",
            "0.15/x",
            "0.15\\x",
            "0.15:x",
            "0.15*x",
            "0.15\"x",
            "0.15\u{0000}",
            "0.15\nx",
            &"a".repeat(129),
        ] {
            assert!(
                super::validate_segment("version", bad).is_err(),
                "accepted {bad:?}"
            );
        }
        assert!(super::validate_segment("version", "0.14.2").is_ok());
        assert!(super::validate_segment("version", "hotfix 2").is_ok());
    }

    #[test]
    fn staged_swap_backs_up_old_files_and_syncs_or_removes_hotfix_with_manifest_records() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let old_dll = b"old dll";
        let new_dll = b"new wider dll";
        let old_hotfix = b"old hotfix";
        let new_hotfix = b"new hotfix bytes";
        std::fs::create_dir_all(cached_dll_path(root).unwrap().parent().unwrap()).unwrap();
        std::fs::write(cached_dll_path(root).unwrap(), old_dll).unwrap();
        std::fs::write(cached_hotfix_path(root), old_hotfix).unwrap();
        let mut previous = state("0.14.1", old_dll);
        previous.hotfix = "hotfix 1".to_owned();
        previous.hotfix_sha256 = digest(old_hotfix);
        let meta = RemoteMeta {
            version: "0.15.0".to_owned(),
            sha256: digest(new_dll),
            hotfix: "hotfix 2".to_owned(),
            hotfix_sha256: digest(new_hotfix),
        };
        let staged = root.join("OpenWF-Core/Bootstrapper/.staging-test");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("dwmapi.dll"), new_dll).unwrap();
        std::fs::write(staged.join("Hotfix.owf"), new_hotfix).unwrap();
        let next = install_staged_cache(root, &staged, &previous, &meta, "12345").unwrap();
        assert_eq!(
            std::fs::read(cached_dll_path(root).unwrap()).unwrap(),
            new_dll
        );
        assert_eq!(std::fs::read(cached_hotfix_path(root)).unwrap(), new_hotfix);
        assert!(
            !root.join("OpenWF-Core/Bootstrapper/backups/12345").exists(),
            "completed update removes its temporary backup folder"
        );

        let instance = root.join("Games/demo");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), old_dll).unwrap();
        std::fs::write(instance.join("OpenWF/Hotfix.owf"), old_hotfix).unwrap();
        write_staged_manifest(&instance, "steam:1", "28.9.9", "dwmapi.dll", "op", "", None)
            .unwrap();
        sync_bootstrapper_to_instance(root, &instance, &next).unwrap();
        assert_eq!(std::fs::read(instance.join("dwmapi.dll")).unwrap(), new_dll);
        assert_eq!(
            std::fs::read(instance.join("OpenWF/Hotfix.owf")).unwrap(),
            new_hotfix
        );
        assert_eq!(verify_installed(&instance, false).status, "ok");
        let manifest = load_manifest(&instance).unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.path == "OpenWF/Hotfix.owf")
        );
        assert_eq!(
            manifest
                .files
                .iter()
                .find(|file| file.path == "dwmapi.dll")
                .unwrap()
                .sha256,
            digest(new_dll)
        );

        // A newer release clears meta.hotfix. The DLL digest is unchanged, so
        // only the stale Launcher/cache/instance hotfix and its manifest record vanish.
        let cleared = RemoteMeta {
            version: "0.15.1".to_owned(),
            sha256: digest(new_dll),
            hotfix: String::new(),
            hotfix_sha256: String::new(),
        };
        let empty_staged = root.join("OpenWF-Core/Bootstrapper/.staging-clear");
        std::fs::create_dir_all(&empty_staged).unwrap();
        let cleared_state =
            install_staged_cache(root, &empty_staged, &next, &cleared, "67890").unwrap();
        assert!(!cached_hotfix_path(root).exists());
        assert!(!root.join("OpenWF-Core/Bootstrapper/backups/67890").exists());
        assert_eq!(
            std::fs::read(cached_dll_path(root).unwrap()).unwrap(),
            new_dll
        );
        sync_bootstrapper_to_instance(root, &instance, &cleared_state).unwrap();
        assert!(!instance.join("OpenWF/Hotfix.owf").exists());
        assert_eq!(verify_installed(&instance, false).status, "ok");
    }

    #[test]
    fn offline_check_is_non_fatal_and_leaves_existing_cache_in_place() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(cached_dll_path(root).unwrap().parent().unwrap()).unwrap();
        std::fs::write(cached_dll_path(root).unwrap(), b"existing dll").unwrap();
        let outcome = offline_outcome(root, "simulated DNS failure".to_owned());
        assert_eq!(outcome.status, "offline");
        assert!(!outcome.updated);
        assert!(outcome.warnings[0].contains("simulated DNS failure"));
        assert_eq!(
            std::fs::read(cached_dll_path(root).unwrap()).unwrap(),
            b"existing dll"
        );
        let saved = super::load_state(root).unwrap();
        assert_eq!(saved.last_check.unwrap().status, "offline");
    }

    #[test]
    fn bootstrapper_sync_and_deploy_refuse_junctioned_directories_and_targets() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let old_dll = b"old installed dll";
        let new_dll = b"new verified cached dll";
        let old_hotfix = b"old installed hotfix";
        let new_hotfix = b"new verified cached hotfix";
        std::fs::create_dir_all(cached_dll_path(&root).unwrap().parent().unwrap()).unwrap();
        std::fs::write(cached_dll_path(&root).unwrap(), new_dll).unwrap();
        std::fs::write(cached_hotfix_path(&root), new_hotfix).unwrap();
        let mut pinned = state("0.15.0", new_dll);
        pinned.hotfix = "hotfix".to_owned();
        pinned.hotfix_sha256 = digest(new_hotfix);

        // Games junction: sync refuses before reading an instance or cached manifest.
        let outside_games = temp.path().join("outside-games");
        let outside_instance = outside_games.join("demo");
        std::fs::create_dir_all(outside_instance.join("OpenWF")).unwrap();
        std::fs::write(outside_instance.join("Warframe.x64.exe"), b"outside game").unwrap();
        std::fs::write(outside_instance.join("dwmapi.dll"), old_dll).unwrap();
        std::fs::write(outside_instance.join("OpenWF/Hotfix.owf"), old_hotfix).unwrap();
        write_staged_manifest(
            &outside_instance,
            "steam:1",
            "28.9.9",
            "dwmapi.dll",
            "op",
            "",
            None,
        )
        .unwrap();
        let games = root.join("Games");
        make_junction(&games, &outside_games);
        let error = sync_bootstrapper_to_instance(&root, &games.join("demo"), &pinned)
            .expect_err("Games junction must be refused");
        assert!(error.contains("Games"), "{error}");
        assert_eq!(
            std::fs::read(outside_instance.join("OpenWF/Hotfix.owf")).unwrap(),
            old_hotfix
        );
        assert_eq!(
            std::fs::read(outside_instance.join("dwmapi.dll")).unwrap(),
            old_dll
        );
        std::fs::remove_dir(&games).unwrap();

        // Instance junction: refused after Games check but before manifest or OpenWF reads.
        std::fs::create_dir_all(&games).unwrap();
        let via_games = games.join("demo");
        make_junction(&via_games, &outside_instance);
        let error = sync_bootstrapper_to_instance(&root, &via_games, &pinned)
            .expect_err("instance junction must be refused");
        assert!(error.contains("installed build folder"), "{error}");
        assert_eq!(
            std::fs::read(outside_instance.join("OpenWF/Hotfix.owf")).unwrap(),
            old_hotfix
        );
        std::fs::remove_dir(&via_games).unwrap();

        // OpenWF junction: refuse before replacing the DLL or reading/writing the hotfix.
        let instance = games.join("demo");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), old_dll).unwrap();
        std::fs::write(instance.join("OpenWF/Hotfix.owf"), old_hotfix).unwrap();
        write_staged_manifest(&instance, "steam:1", "28.9.9", "dwmapi.dll", "op", "", None)
            .unwrap();
        std::fs::remove_dir_all(instance.join("OpenWF")).unwrap();
        let outside_openwf = temp.path().join("outside-openwf");
        std::fs::create_dir_all(&outside_openwf).unwrap();
        std::fs::write(outside_openwf.join("Hotfix.owf"), old_hotfix).unwrap();
        let openwf = instance.join("OpenWF");
        make_junction(&openwf, &outside_openwf);
        let error = sync_bootstrapper_to_instance(&root, &instance, &pinned)
            .expect_err("OpenWF junction must be refused");
        assert!(error.contains("OpenWF"), "{error}");
        assert_eq!(
            std::fs::read(openwf.join("Hotfix.owf")).unwrap(),
            old_hotfix
        );
        assert_eq!(std::fs::read(instance.join("dwmapi.dll")).unwrap(), old_dll);
        std::fs::remove_dir(&openwf).unwrap();

        // A junction named Hotfix.owf must not be treated as a normal target file.
        std::fs::create_dir_all(&openwf).unwrap();
        let outside_target = temp.path().join("outside-target");
        std::fs::create_dir_all(&outside_target).unwrap();
        std::fs::write(outside_target.join("keep.txt"), b"target stays").unwrap();
        let linked_hotfix = openwf.join("Hotfix.owf");
        make_junction(&linked_hotfix, &outside_target);
        let error = sync_bootstrapper_to_instance(&root, &instance, &pinned)
            .expect_err("Hotfix.owf junction must be refused");
        assert!(error.contains("Hotfix.owf"), "{error}");
        assert_eq!(
            std::fs::read(outside_target.join("keep.txt")).unwrap(),
            b"target stays"
        );
        assert_eq!(std::fs::read(instance.join("dwmapi.dll")).unwrap(), old_dll);
        std::fs::remove_dir(&linked_hotfix).unwrap();

        // deploy_verified_file independently refuses traversing a linked parent
        // and refuses a reparse point at the target itself.
        let source = root.join("verified-source.bin");
        std::fs::write(&source, b"verified source").unwrap();
        let source_sha = digest(b"verified source");
        let outside_deploy = temp.path().join("outside-deploy");
        std::fs::create_dir_all(&outside_deploy).unwrap();
        let linked_parent = root.join("linked-parent");
        make_junction(&linked_parent, &outside_deploy);
        assert!(
            deploy_verified_file(&source, &linked_parent.join("target.bin"), &source_sha).is_err()
        );
        assert!(!outside_deploy.join("target.bin").exists());
        std::fs::remove_dir(&linked_parent).unwrap();

        let real_parent = root.join("real-parent");
        std::fs::create_dir_all(&real_parent).unwrap();
        let outside_file_target = temp.path().join("outside-file-target");
        std::fs::create_dir_all(&outside_file_target).unwrap();
        std::fs::write(outside_file_target.join("keep.txt"), b"outside target").unwrap();
        let linked_target = real_parent.join("target.bin");
        make_junction(&linked_target, &outside_file_target);
        assert!(deploy_verified_file(&source, &linked_target, &source_sha).is_err());
        assert_eq!(
            std::fs::read(outside_file_target.join("keep.txt")).unwrap(),
            b"outside target"
        );
        assert!(!outside_file_target.join("target.bin").exists());
        std::fs::remove_dir(&linked_target).unwrap();
    }

    #[test]
    fn failed_cache_transaction_removes_files_that_did_not_previously_exist() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let previous = state("0.14.2", b"old dll");
        let new_dll = b"brand new dll";
        let meta = RemoteMeta {
            version: "0.15.0".to_owned(),
            sha256: digest(new_dll),
            hotfix: "hotfix 1".to_owned(),
            hotfix_sha256: digest(b"missing hotfix"),
        };
        let staged = root.join("OpenWF-Core/Bootstrapper/.staging-fail");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(staged.join("dwmapi.dll"), new_dll).unwrap();
        // The staged hotfix is intentionally absent, so activation fails
        // after the new DLL was already moved into the cache.
        assert!(install_staged_cache(root, &staged, &previous, &meta, "42").is_err());
        assert!(!cached_dll_path(root).unwrap().exists());
        assert!(!super::state_path(root).exists());
    }

    #[test]
    fn unused_hotfix_helper_does_not_change_valid_manifest_state() {
        let temp = tempdir().unwrap();
        let instance = temp.path();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"dll").unwrap();
        write_staged_manifest(instance, "patch:1", "28.9.9", "dwmapi.dll", "op", "", None).unwrap();
        assert!(!update_hotfix_record(instance, None).unwrap());
        assert_eq!(verify_installed(instance, false).status, "ok");
    }
}
