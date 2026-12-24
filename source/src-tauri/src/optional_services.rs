//! Verified, optional OpenWF components installed below
//! `OpenWF-Core\Services` and the server-wide stripped-assets folder inside
//! `OpenWF-Core\SpaceNinjaServer`.
//!
//! Every URL, byte count, and SHA-256 comes from the embedded policy below.
//! Downloads use the shared resumable downloader and run as observable jobs.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::download::{DownloadRequest, download};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::runtime_manifest::verify_runtime;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};

const OPTIONAL_SERVICES_JSON: &str = include_str!("../resources/optional-services.json");
pub const CHAT_CONFIG_EXECUTABLE: &str = r"..\Services\warframe-irc-server\warframe-irc-server.exe";
pub const HUB_CONFIG_EXECUTABLE: &str = r"..\Services\warframe-hub-server\warframe-hub-server.exe";
const STRIPPED_ASSETS_STAGING_HEADROOM_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OptionalServicesPolicy {
    schema_version: u32,
    stripped_assets: StrippedAssetsPolicy,
    chat: ServicePolicy,
    hub: ServicePolicy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StrippedAssetsPolicy {
    version: String,
    url: String,
    size_bytes: u64,
    sha256: String,
    archive_root: String,
    download_file: String,
    destination: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ServiceDelivery {
    Zip,
    Executable,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServicePolicy {
    label: String,
    version: String,
    url: String,
    size_bytes: u64,
    sha256: String,
    delivery: ServiceDelivery,
    download_file: String,
    destination: String,
    executable: String,
    executable_sha256: String,
    config_executable: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceId {
    Chat,
    Hub,
}

impl ServiceId {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "chat" => Some(Self::Chat),
            "hub" => Some(Self::Hub),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Hub => "hub",
        }
    }

    fn policy(self, policy: &OptionalServicesPolicy) -> &ServicePolicy {
        match self {
            Self::Chat => &policy.chat,
            Self::Hub => &policy.hub,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalServiceInfo {
    pub id: &'static str,
    pub label: String,
    pub version: String,
    pub installed: bool,
    pub executable_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalServicesStatus {
    pub chat: OptionalServiceInfo,
    pub hub: OptionalServiceInfo,
    pub runtime_ready: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrippedAssetsStatus {
    pub installed: bool,
    pub version: String,
    pub destination: String,
    pub archive_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionalServiceReceipt {
    pub service: &'static str,
    pub label: String,
    pub version: String,
    pub executable_path: String,
    pub archive_bytes: u64,
    pub archive_sha256: String,
    pub already_installed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StrippedAssetsReceipt {
    pub version: String,
    pub destination: String,
    pub archive_bytes: u64,
    pub archive_sha256: String,
    pub already_installed: bool,
}

fn validate_sha256(label: &str, value: &str) -> Result<(), String> {
    if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("{label} must have a 64-character SHA-256"))
    }
}

fn validate_relative(label: &str, value: &str) -> Result<(), String> {
    let path = Path::new(value);
    if value.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("{label} must be a relative path without traversal"));
    }
    Ok(())
}

fn validate_https_host(label: &str, value: &str, host: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value).map_err(|error| format!("{label} URL: {error}"))?;
    if url.scheme() != "https" || url.host_str() != Some(host) {
        return Err(format!("{label} must use HTTPS on {host}"));
    }
    Ok(())
}

fn validate_file_name(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || Path::new(value).file_name().and_then(|name| name.to_str()) != Some(value)
        || value == "."
        || value == ".."
    {
        return Err(format!("{label} must be a single file name"));
    }
    Ok(())
}

fn validate_service(label: &str, service: &ServicePolicy) -> Result<(), String> {
    validate_https_host(label, &service.url, "github.com")?;
    validate_sha256(&format!("{label} archive SHA-256"), &service.sha256)?;
    validate_sha256(
        &format!("{label} executable SHA-256"),
        &service.executable_sha256,
    )?;
    if service.size_bytes == 0 || service.version.is_empty() || service.label.is_empty() {
        return Err(format!(
            "{label} policy has an empty version, label, or size"
        ));
    }
    validate_relative(&format!("{label} download path"), &service.download_file)?;
    validate_relative(&format!("{label} destination"), &service.destination)?;
    validate_file_name(&format!("{label} executable"), &service.executable)?;
    if !service.download_file.starts_with("services\\")
        || !service.destination.starts_with("OpenWF-Core\\Services\\")
    {
        return Err(format!(
            "{label} must download under Launcher/cache/services and install under OpenWF-Core/Services"
        ));
    }
    Ok(())
}

impl OptionalServicesPolicy {
    fn load() -> Result<Self, String> {
        let policy: Self = serde_json::from_str(OPTIONAL_SERVICES_JSON)
            .map_err(|error| format!("optional-services.json is invalid: {error}"))?;
        if policy.schema_version != 1 {
            return Err(format!(
                "unsupported optional-services schema {}",
                policy.schema_version
            ));
        }
        let stripped = &policy.stripped_assets;
        validate_https_host("stripped assets", &stripped.url, "codeload.github.com")?;
        validate_sha256("stripped assets SHA-256", &stripped.sha256)?;
        if stripped.size_bytes == 0
            || stripped.version.is_empty()
            || stripped.archive_root != format!("stripped-assets-{}", stripped.version)
            || !stripped
                .url
                .ends_with(&format!("/zip/{}", stripped.version))
        {
            return Err("stripped-assets policy has inconsistent pinned metadata".to_owned());
        }
        validate_file_name("stripped-assets archive root", &stripped.archive_root)?;
        validate_relative("stripped-assets download path", &stripped.download_file)?;
        validate_relative("stripped-assets destination", &stripped.destination)?;
        if !stripped.download_file.starts_with("services\\")
            || stripped.destination != r"OpenWF-Core\SpaceNinjaServer\static\data\stripped-assets"
        {
            return Err(
                "stripped assets must download under Launcher/cache/services and install server-wide under OpenWF-Core/SpaceNinjaServer/static/data/stripped-assets"
                    .to_owned(),
            );
        }
        validate_service("chat", &policy.chat)?;
        validate_service("hub", &policy.hub)?;
        if policy.chat.delivery != ServiceDelivery::Zip
            || policy.hub.delivery != ServiceDelivery::Executable
            || policy.chat.config_executable != CHAT_CONFIG_EXECUTABLE
            || policy.hub.config_executable != HUB_CONFIG_EXECUTABLE
        {
            return Err("optional service delivery or config executable policy changed".to_owned());
        }
        Ok(policy)
    }
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_file()
            && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
    })
}

fn regular_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_dir()
            && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
    })
}

fn hash_file(path: &Path) -> Result<String, String> {
    crate::file_ops::sha256_file(path).map_err(|error| format!("{}: {error}", path.display()))
}

pub fn runtime_ready(root: &Path) -> bool {
    let layout = LauncherLayout::new(root);
    layout.runtime_manifest_file().is_file()
        && layout.server_dir().join("src").join("index.ts").is_file()
}

fn service_executable_path(policy: &OptionalServicesPolicy, root: &Path, id: ServiceId) -> PathBuf {
    let service = id.policy(policy);
    LauncherLayout::new(root)
        .resolve_root_relative(&service.destination)
        .unwrap_or_default()
        .join(&service.executable)
}

fn chat_certificates_ready(root: &Path) -> bool {
    let certs = LauncherLayout::new(root).server_cert_dir();
    regular_directory(&certs)
        && regular_file(&certs.join("cert.pem"))
        && regular_file(&certs.join("key.pem"))
}

fn service_installed(policy: &OptionalServicesPolicy, root: &Path, id: ServiceId) -> bool {
    let service = id.policy(policy);
    let executable = service_executable_path(policy, root, id);
    if !regular_file(&executable)
        || hash_file(&executable).ok().as_deref() != Some(service.executable_sha256.as_str())
    {
        return false;
    }
    match id {
        ServiceId::Chat => {
            let certs = LauncherLayout::new(root)
                .resolve_root_relative(&service.destination)
                .unwrap_or_default()
                .join("cert");
            regular_file(&certs.join("cert.pem"))
                && regular_file(&certs.join("key.pem"))
                && chat_certificates_ready(root)
        }
        ServiceId::Hub => true,
    }
}

fn directory_has_entries(path: &Path) -> bool {
    fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some_and(|entry| entry.is_ok())
}

/// Whether the pinned optional executable (and, for chat, its certificates)
/// is present and verified. Used before enabling auto-start in SNS config.
pub fn service_is_installed(root: &Path, id: ServiceId) -> bool {
    OptionalServicesPolicy::load().is_ok_and(|policy| service_installed(&policy, root, id))
}

fn stripped_assets_installed(policy: &OptionalServicesPolicy, root: &Path) -> bool {
    let target = LauncherLayout::new(root)
        .resolve_root_relative(&policy.stripped_assets.destination)
        .unwrap_or_default();
    regular_directory(&target)
        && regular_directory(&target.join("0"))
        && directory_has_entries(&target.join("0"))
}

fn compute_optional_services_status(
    root: &Path,
) -> Result<OptionalServicesStatus, SessionCommandError> {
    let policy = OptionalServicesPolicy::load()
        .map_err(|message| SessionCommandError::new("optional_services_invalid", message, false))?;
    let info = |id: ServiceId| {
        let service = id.policy(&policy);
        OptionalServiceInfo {
            id: id.as_str(),
            label: service.label.clone(),
            version: service.version.clone(),
            installed: service_installed(&policy, root, id),
            executable_path: service_executable_path(&policy, root, id)
                .to_string_lossy()
                .into_owned(),
        }
    };
    Ok(OptionalServicesStatus {
        chat: info(ServiceId::Chat),
        hub: info(ServiceId::Hub),
        runtime_ready: runtime_ready(root),
    })
}

pub(crate) fn optional_services_status_for_root(
    root: &Path,
) -> Result<OptionalServicesStatus, SessionCommandError> {
    compute_optional_services_status(root)
}

#[tauri::command]
pub async fn get_optional_services_status(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<OptionalServicesStatus, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || optional_services_status_for_root(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "optional_services_status_failed",
                format!("The optional-services status check stopped unexpectedly: {error}"),
                true,
            )
        })?
}

fn stripped_assets_required_bytes(archive_bytes: u64) -> u64 {
    // Keep the downloaded archive while the extracted tree is staged. Reserve
    // twice the archive size for extraction plus explicit safety headroom.
    archive_bytes
        .saturating_mul(3)
        .saturating_add(STRIPPED_ASSETS_STAGING_HEADROOM_BYTES)
}

fn stripped_assets_space_error(
    root: &Path,
    required_bytes: u64,
    available_bytes: u64,
) -> Option<SessionCommandError> {
    if available_bytes >= required_bytes {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required for the stripped-assets download and extracted staging, plus {} safety headroom, but only {} is available. Free space or choose another launcher folder, then try again.",
        root.display(),
        crate::disk_space::format_gb(required_bytes),
        crate::disk_space::format_gb(STRIPPED_ASSETS_STAGING_HEADROOM_BYTES),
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

async fn ensure_stripped_assets_space(
    root: &Path,
    archive_bytes: u64,
) -> Result<(), SessionCommandError> {
    let directory = root.to_path_buf();
    let available =
        tokio::task::spawn_blocking(move || crate::disk_space::available_bytes(&directory))
            .await
            .map_err(|error| {
                failure(
                    "stripped_assets_space_check_failed",
                    format!("The stripped-assets free-space check stopped unexpectedly: {error}"),
                    true,
                )
            })?
            .map_err(|error| {
                failure(
                    "stripped_assets_space_check_failed",
                    format!(
                        "OpenWF could not check free disk space in {}: {error}",
                        root.display()
                    ),
                    true,
                )
            })?;
    if let Some(error) = stripped_assets_space_error(
        root,
        stripped_assets_required_bytes(archive_bytes),
        available,
    ) {
        return Err(error);
    }
    Ok(())
}

pub(crate) fn stripped_assets_status_for_root(
    root: &Path,
) -> Result<StrippedAssetsStatus, SessionCommandError> {
    let policy = OptionalServicesPolicy::load()
        .map_err(|message| SessionCommandError::new("optional_services_invalid", message, false))?;
    let stripped = &policy.stripped_assets;
    Ok(StrippedAssetsStatus {
        installed: stripped_assets_installed(&policy, root),
        version: stripped.version.clone(),
        destination: LauncherLayout::new(root)
            .resolve_root_relative(&stripped.destination)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        archive_bytes: stripped.size_bytes,
    })
}

#[tauri::command]
pub fn get_stripped_assets_status(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<StrippedAssetsStatus, SessionCommandError> {
    stripped_assets_status_for_root(&paths.root())
}

fn failure(code: &str, message: impl Into<String>, retryable: bool) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn cancelled() -> SessionCommandError {
    failure(
        "optional_install_cancelled",
        "Optional component installation was paused or cancelled; retained partial downloads can be reused.",
        true,
    )
}

fn ensure_not_cancelled(handle: &JobHandle) -> Result<(), SessionCommandError> {
    if handle.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

async fn acquire(
    handle: &JobHandle,
    url: &str,
    destination: &Path,
    size_bytes: u64,
    sha256: &str,
    label: &str,
    message: &str,
) -> Result<crate::download::DownloadSummary, SessionCommandError> {
    ensure_not_cancelled(handle)?;
    handle.update("downloading", message.to_owned(), Some(0), Some(size_bytes));
    let request = DownloadRequest {
        url: url.to_owned(),
        destination: destination.to_owned(),
        expected_size: Some(size_bytes),
        expected_sha256: Some(sha256.to_owned()),
    };
    let cancel = handle.cancel_flag();
    download(&request, Some(&cancel), |progress| {
        handle.update(
            "downloading",
            message.to_owned(),
            Some(progress.bytes_done),
            progress.bytes_total.or(Some(size_bytes)),
        );
    })
    .await
    .map_err(|error| {
        if error.is_cancelled() || handle.is_cancelled() {
            cancelled()
        } else {
            SessionCommandError {
                code: "optional_download_failed".to_owned(),
                message: format!("Could not download {label}: {error}"),
                detail: Some(format!("{} ({url})", error.code)),
                retryable: error.retryable,
                requires_elevation: false,
                port_conflict: None,
                missing_prerequisites: None,
            }
        }
    })
}

struct StagingDirectory {
    path: PathBuf,
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        // Only the hidden staging directory created below is removed. A
        // successfully renamed service/asset folder no longer exists here.
        if fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(&self.path, &metadata)
        }) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn staging_directory(
    parent: &Path,
    label: &str,
    job_id: &str,
) -> Result<StagingDirectory, SessionCommandError> {
    fs::create_dir_all(parent).map_err(|error| {
        failure(
            "optional_staging_failed",
            format!("Could not create the optional component folder: {error}"),
            true,
        )
    })?;
    let path = parent.join(format!(".installing-{label}-{job_id}"));
    fs::create_dir(&path).map_err(|error| {
        failure(
            "optional_staging_failed",
            format!("Could not create hidden staging for {label}: {error}"),
            true,
        )
    })?;
    Ok(StagingDirectory { path })
}

async fn extract_zip(
    root: &Path,
    archive: &Path,
    staging: &Path,
    handle: &JobHandle,
    label: &str,
) -> Result<(), SessionCommandError> {
    handle.update("extracting", format!("Extracting {label}"), None, None);
    let cancel = handle.cancel_flag();
    let log = LauncherLayout::new(root)
        .services_log_dir()
        .join("components.log");
    crate::runtime_provision::extract_archive_with_tar(
        archive,
        staging,
        &cancel,
        &format!("Extracting {label}"),
        &log,
    )
    .await?;
    ensure_not_cancelled(handle)
}

fn ensure_chat_certificates(
    root: &Path,
    service_directory: &Path,
) -> Result<(), SessionCommandError> {
    let layout = LauncherLayout::new(root);
    let server_cert = layout.server_cert_dir();
    match fs::symlink_metadata(&server_cert) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(&server_cert, &metadata) =>
        {
            if regular_file(&server_cert.join("cert.pem"))
                && regular_file(&server_cert.join("key.pem"))
            {
                return Ok(());
            }
            return Err(failure(
                "chat_certificate_location_conflict",
                "OpenWF-Core\\SpaceNinjaServer\\cert exists but is incomplete. Move that existing folder aside before installing the chat server.",
                false,
            ));
        }
        Ok(_) => {
            return Err(failure(
                "chat_certificate_location_conflict",
                "OpenWF-Core\\SpaceNinjaServer\\cert exists but is not a normal folder. Move it aside before installing the chat server.",
                false,
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(failure(
                "chat_certificate_check_failed",
                format!("Could not inspect OpenWF-Core\\SpaceNinjaServer\\cert: {error}"),
                true,
            ));
        }
    }
    let source_cert = service_directory.join("cert");
    for name in ["cert.pem", "key.pem"] {
        if !regular_file(&source_cert.join(name)) {
            return Err(failure(
                "chat_archive_invalid",
                format!("The verified chat archive did not contain cert\\{name}."),
                false,
            ));
        }
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let server_root = layout.server_dir();
    fs::create_dir_all(&server_root).map_err(|error| {
        failure(
            "chat_certificate_install_failed",
            format!("Could not prepare the SpaceNinjaServer folder for chat certificates: {error}"),
            true,
        )
    })?;
    let temporary = server_root.join(format!(".cert-installing-{stamp}"));
    fs::create_dir(&temporary).map_err(|error| {
        failure(
            "chat_certificate_install_failed",
            format!("Could not stage chat certificates: {error}"),
            true,
        )
    })?;
    let staged = StagingDirectory {
        path: temporary.clone(),
    };
    for name in ["cert.pem", "key.pem"] {
        fs::copy(source_cert.join(name), temporary.join(name)).map_err(|error| {
            failure(
                "chat_certificate_install_failed",
                format!("Could not copy chat certificate {name}: {error}"),
                true,
            )
        })?;
    }
    fs::rename(&temporary, &server_cert).map_err(|error| {
        failure(
            "chat_certificate_install_failed",
            format!("Could not activate chat certificates for SpaceNinjaServer: {error}"),
            true,
        )
    })?;
    drop(staged);
    Ok(())
}

fn stage_direct_executable(
    service: &ServicePolicy,
    download_path: &Path,
    staging: &Path,
) -> Result<(), SessionCommandError> {
    let staged_executable = staging.join(&service.executable);
    fs::copy(download_path, &staged_executable).map_err(|error| {
        failure(
            "optional_staging_failed",
            format!("Could not stage {}: {error}", service.label),
            true,
        )
    })?;
    Ok(())
}

fn find_stripped_archive_root(staging: &Path, expected_archive_root: &str) -> Option<PathBuf> {
    let mut entries = fs::read_dir(staging)
        .ok()?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    if entries.len() != 1 {
        return None;
    }
    let path = entries.pop()?.path();
    (regular_directory(&path)
        && path.file_name().and_then(|name| name.to_str()) == Some(expected_archive_root)
        && regular_directory(&path.join("0"))
        && directory_has_entries(&path.join("0")))
    .then_some(path)
}

async fn install_service_worker(
    root: &Path,
    id: ServiceId,
    handle: &JobHandle,
) -> Result<OptionalServiceReceipt, SessionCommandError> {
    let policy = OptionalServicesPolicy::load()
        .map_err(|message| failure("optional_services_invalid", message, false))?;
    let service = id.policy(&policy);
    let layout = LauncherLayout::new(root);
    let executable_path = service_executable_path(&policy, root, id);
    let receipt = |already_installed| OptionalServiceReceipt {
        service: id.as_str(),
        label: service.label.clone(),
        version: service.version.clone(),
        executable_path: executable_path.to_string_lossy().into_owned(),
        archive_bytes: service.size_bytes,
        archive_sha256: service.sha256.clone(),
        already_installed,
    };
    let target = layout
        .resolve_root_relative(&service.destination)
        .unwrap_or_default();
    if service_installed(&policy, root, id) {
        return Ok(receipt(true));
    }
    if target.exists() {
        if id == ServiceId::Chat
            && regular_file(&target.join(&service.executable))
            && hash_file(&target.join(&service.executable)).ok().as_deref()
                == Some(service.executable_sha256.as_str())
        {
            // The executable survived but SpaceNinjaServer's certificate copy
            // is missing. Finish that repair without downloading again.
            ensure_chat_certificates(root, &target)?;
            return Ok(receipt(true));
        }
        return Err(failure(
            "optional_service_target_exists",
            format!(
                "{} already exists at {} but does not match the pinned installation. Move it aside and try again.",
                service.label,
                target.display()
            ),
            false,
        ));
    }
    ensure_not_cancelled(handle)?;
    let download_path = layout
        .resolve_cache_relative(&service.download_file)
        .map_err(|message| failure("optional_services_invalid", message, false))?;
    let summary = acquire(
        handle,
        &service.url,
        &download_path,
        service.size_bytes,
        &service.sha256,
        &service.label,
        &format!("Downloading {} {}", service.label, service.version),
    )
    .await?;
    handle.update(
        "verifying",
        format!("Verified {} {} archive", service.label, service.version),
        Some(summary.bytes),
        Some(summary.bytes),
    );
    let services_root = layout.services_dir();
    let staging = staging_directory(&services_root, id.as_str(), &handle.view().id)?;
    match service.delivery {
        ServiceDelivery::Zip => {
            extract_zip(root, &download_path, &staging.path, handle, &service.label).await?;
        }
        ServiceDelivery::Executable => {
            stage_direct_executable(service, &download_path, &staging.path)?;
        }
    }
    ensure_not_cancelled(handle)?;
    handle.update(
        "installing",
        format!("Activating {} {}", service.label, service.version),
        Some(summary.bytes),
        Some(summary.bytes),
    );
    let staged_executable = staging.path.join(&service.executable);
    if !regular_file(&staged_executable)
        || hash_file(&staged_executable).ok().as_deref() != Some(service.executable_sha256.as_str())
    {
        return Err(failure(
            "optional_service_executable_invalid",
            format!(
                "{} {} did not contain the pinned {} executable.",
                service.label, service.version, service.executable
            ),
            false,
        ));
    }
    if id == ServiceId::Chat {
        ensure_chat_certificates(root, &staging.path)?;
    }
    if target.exists() {
        return Err(failure(
            "optional_service_target_exists",
            format!(
                "{} appeared at {} while installing. Nothing was overwritten.",
                service.label,
                target.display()
            ),
            false,
        ));
    }
    fs::rename(&staging.path, &target).map_err(|error| {
        failure(
            "optional_service_activation_failed",
            format!("Could not activate {}: {error}", service.label),
            true,
        )
    })?;
    drop(staging);
    Ok(receipt(false))
}

async fn install_stripped_worker(
    root: &Path,
    handle: &JobHandle,
) -> Result<StrippedAssetsReceipt, SessionCommandError> {
    let policy = OptionalServicesPolicy::load()
        .map_err(|message| failure("optional_services_invalid", message, false))?;
    let stripped = &policy.stripped_assets;
    let layout = LauncherLayout::new(root);
    let target = layout
        .resolve_root_relative(&stripped.destination)
        .unwrap_or_default();
    let receipt = |already_installed| StrippedAssetsReceipt {
        version: stripped.version.clone(),
        destination: target.to_string_lossy().into_owned(),
        archive_bytes: stripped.size_bytes,
        archive_sha256: stripped.sha256.clone(),
        already_installed,
    };
    if stripped_assets_installed(&policy, root) {
        return Ok(receipt(true));
    }
    if target.exists() {
        return Err(failure(
            "stripped_assets_target_exists",
            format!(
                "An existing folder at {} was not recognized as a complete stripped-assets install. Move it aside and try again.",
                target.display()
            ),
            false,
        ));
    }
    ensure_not_cancelled(handle)?;
    let download_path = layout
        .resolve_cache_relative(&stripped.download_file)
        .map_err(|message| failure("optional_services_invalid", message, false))?;
    let summary = acquire(
        handle,
        &stripped.url,
        &download_path,
        stripped.size_bytes,
        &stripped.sha256,
        "stripped assets",
        "Downloading stripped assets",
    )
    .await?;
    let parent = target.parent().ok_or_else(|| {
        failure(
            "stripped_assets_layout_invalid",
            "The stripped-assets destination has no parent folder.",
            false,
        )
    })?;
    let staging = staging_directory(parent, "stripped-assets", &handle.view().id)?;
    extract_zip(
        root,
        &download_path,
        &staging.path,
        handle,
        "stripped assets",
    )
    .await?;
    ensure_not_cancelled(handle)?;
    let extracted_root = find_stripped_archive_root(&staging.path, &stripped.archive_root)
        .ok_or_else(|| {
            failure(
                "stripped_assets_archive_invalid",
                "The verified archive did not contain the expected single stripped-assets folder.",
                false,
            )
        })?;
    handle.update(
        "installing",
        "Adding stripped assets to SpaceNinjaServer",
        Some(summary.bytes),
        Some(summary.bytes),
    );
    if target.exists() {
        return Err(failure(
            "stripped_assets_target_exists",
            format!(
                "{} appeared while installing. Nothing was overwritten.",
                target.display()
            ),
            false,
        ));
    }
    fs::rename(&extracted_root, &target).map_err(|error| {
        failure(
            "stripped_assets_activation_failed",
            format!("Could not activate stripped assets: {error}"),
            true,
        )
    })?;
    drop(staging);
    Ok(receipt(false))
}

fn fail_job(handle: &JobHandle, error: SessionCommandError) {
    if handle.is_cancelled() || error.code == "optional_install_cancelled" {
        handle.cancelled();
    } else {
        handle.fail(JobError {
            code: error.code,
            message: error.message,
            detail: error.detail,
            retryable: error.retryable,
        });
    }
}

async fn preflight_job(
    paths: &AppPaths,
    sessions: &SessionManager,
) -> Result<PathBuf, SessionCommandError> {
    sessions.reap_exited_game().await;
    if sessions.is_occupied().await {
        return Err(failure(
            "service_session_active",
            "Stop the OpenWF session before installing optional components.",
            false,
        ));
    }
    let root = paths.root();
    if !runtime_ready(&root) {
        return Err(failure(
            "runtime_incomplete",
            "Install the OpenWF runtime before adding optional services or stripped assets.",
            false,
        ));
    }
    let root_for_verify = root.clone();
    tokio::task::spawn_blocking(move || verify_runtime(&root_for_verify))
        .await
        .map_err(|error| {
            failure(
                "runtime_check_failed",
                format!("Runtime verification task failed: {error}"),
                true,
            )
        })?
        .map_err(|error| {
            failure(
                "runtime_incomplete",
                format!("The OpenWF runtime is not ready: {error}"),
                false,
            )
        })?;
    Ok(root)
}

#[tauri::command]
pub async fn start_optional_service_install(
    service: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "installing an optional service")?;
    let id = ServiceId::parse(&service).ok_or_else(|| {
        failure(
            "invalid_optional_service",
            "Only the OpenWF chat server and hub server can be installed here.",
            false,
        )
    })?;
    let Some(job) = jobs.try_create_exclusive("service", id.as_str(), None, true) else {
        return Err(failure(
            "jobs_busy",
            "Another preparation, installation, runtime, or optional-component job is already running.",
            false,
        ));
    };
    let root = match preflight_job(paths.inner().as_ref(), sessions.inner().as_ref()).await {
        Ok(root) => root,
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(error);
        }
    };
    let policy = match OptionalServicesPolicy::load() {
        Ok(policy) => policy,
        Err(message) => {
            jobs.rollback_create(&job);
            return Err(failure("optional_services_invalid", message, false));
        }
    };
    let service_policy = id.policy(&policy).clone();
    let handle = job.clone();
    tauri::async_runtime::spawn(async move {
        handle.update(
            "starting",
            format!(
                "Preparing {} {}",
                service_policy.label, service_policy.version
            ),
            Some(0),
            Some(service_policy.size_bytes),
        );
        match install_service_worker(&root, id, &handle).await {
            Ok(receipt) => {
                let already = receipt.already_installed;
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                handle.succeed(
                    result,
                    if already {
                        "Optional service is already installed"
                    } else {
                        "Optional service verified and installed"
                    },
                );
            }
            Err(error) => fail_job(&handle, error),
        }
    });
    Ok(job.view())
}

#[tauri::command]
pub async fn start_stripped_assets_install(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "installing stripped assets")?;
    let Some(job) = jobs.try_create_exclusive("strippedAssets", "stripped-assets", None, true)
    else {
        return Err(failure(
            "jobs_busy",
            "Another preparation, installation, runtime, or optional-component job is already running.",
            false,
        ));
    };
    let root = match preflight_job(paths.inner().as_ref(), sessions.inner().as_ref()).await {
        Ok(root) => root,
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(error);
        }
    };
    let policy = match OptionalServicesPolicy::load() {
        Ok(policy) => policy,
        Err(message) => {
            jobs.rollback_create(&job);
            return Err(failure("optional_services_invalid", message, false));
        }
    };
    if let Err(error) = ensure_stripped_assets_space(&root, policy.stripped_assets.size_bytes).await
    {
        jobs.rollback_create(&job);
        return Err(error);
    }
    let handle = job.clone();
    tauri::async_runtime::spawn(async move {
        handle.update(
            "starting",
            "Preparing the official stripped-assets archive",
            Some(0),
            Some(policy.stripped_assets.size_bytes),
        );
        match install_stripped_worker(&root, &handle).await {
            Ok(receipt) => {
                let already = receipt.already_installed;
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                handle.succeed(
                    result,
                    if already {
                        "Stripped assets are already installed"
                    } else {
                        "Stripped assets verified and installed for SpaceNinjaServer"
                    },
                );
            }
            Err(error) => fail_job(&handle, error),
        }
    });
    Ok(job.view())
}

#[cfg(test)]
mod tests {
    use super::{
        CHAT_CONFIG_EXECUTABLE, HUB_CONFIG_EXECUTABLE, OptionalServicesPolicy,
        STRIPPED_ASSETS_STAGING_HEADROOM_BYTES, ServiceDelivery, ServiceId,
        ensure_chat_certificates, find_stripped_archive_root, regular_directory, regular_file,
        service_installed, stage_direct_executable, staging_directory, stripped_assets_installed,
        stripped_assets_required_bytes, stripped_assets_space_error,
    };
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn embedded_policy_has_verified_pins_and_managed_relative_paths() {
        let policy = OptionalServicesPolicy::load().expect("valid optional services policy");
        assert!(policy.stripped_assets.url.contains("codeload.github.com"));
        assert!(
            policy
                .chat
                .url
                .contains("/releases/download/1.6.2/Windows.zip")
        );
        assert!(policy.hub.url.ends_with("/1.3.1/warframe-hub-server.exe"));
        assert_eq!(policy.chat.delivery, ServiceDelivery::Zip);
        assert_eq!(policy.hub.delivery, ServiceDelivery::Executable);
        assert_eq!(CHAT_CONFIG_EXECUTABLE, policy.chat.config_executable);
        assert_eq!(HUB_CONFIG_EXECUTABLE, policy.hub.config_executable);
        assert!(CHAT_CONFIG_EXECUTABLE.starts_with(r"..\Services\"));
        assert!(!CHAT_CONFIG_EXECUTABLE.contains("..\\..\\"));
    }

    #[test]
    fn status_requires_pinned_executable_digest_and_chat_certificates() {
        let policy = OptionalServicesPolicy::load().unwrap();
        let temp = tempdir().unwrap();
        let root = temp.path();
        let hub_dir = root.join("OpenWF-Core/Services/warframe-hub-server");
        std::fs::create_dir_all(&hub_dir).unwrap();
        std::fs::write(
            hub_dir.join("warframe-hub-server.exe"),
            b"not the pinned executable",
        )
        .unwrap();
        assert!(!service_installed(&policy, root, ServiceId::Hub));
        assert!(regular_directory(&hub_dir));
        assert!(regular_file(&hub_dir.join("warframe-hub-server.exe")));

        // Synthetic test policy data: status checks the configured digest and
        // required certificate placement without network access.
        let mut synthetic = policy.clone();
        let hub_bytes = b"hub-test-binary";
        synthetic.hub.executable_sha256 = digest(hub_bytes);
        std::fs::write(hub_dir.join("warframe-hub-server.exe"), hub_bytes).unwrap();
        assert!(service_installed(&synthetic, root, ServiceId::Hub));

        let chat_dir = root.join("OpenWF-Core/Services/warframe-irc-server");
        std::fs::create_dir_all(chat_dir.join("cert")).unwrap();
        let chat_bytes = b"irc-test-binary";
        synthetic.chat.executable_sha256 = digest(chat_bytes);
        std::fs::write(chat_dir.join("warframe-irc-server.exe"), chat_bytes).unwrap();
        std::fs::write(chat_dir.join("cert/cert.pem"), b"cert").unwrap();
        std::fs::write(chat_dir.join("cert/key.pem"), b"key").unwrap();
        assert!(!service_installed(&synthetic, root, ServiceId::Chat));
        let server_cert = root.join("OpenWF-Core/SpaceNinjaServer/cert");
        std::fs::create_dir_all(&server_cert).unwrap();
        std::fs::write(server_cert.join("cert.pem"), b"cert").unwrap();
        std::fs::write(server_cert.join("key.pem"), b"key").unwrap();
        assert!(service_installed(&synthetic, root, ServiceId::Chat));
    }

    #[test]
    fn stripped_assets_status_requires_the_served_zero_directory() {
        let policy = OptionalServicesPolicy::load().unwrap();
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join(&policy.stripped_assets.destination);
        assert!(!stripped_assets_installed(&policy, root));
        std::fs::create_dir_all(target.join("0")).unwrap();
        assert!(!stripped_assets_installed(&policy, root));
        std::fs::write(target.join("0/asset.bin"), b"asset").unwrap();
        assert!(stripped_assets_installed(&policy, root));
    }

    #[test]
    fn staged_hub_payload_is_digest_checked_and_only_then_activated() {
        let mut policy = OptionalServicesPolicy::load().unwrap();
        let bytes = b"verified synthetic hub executable";
        policy.hub.executable_sha256 = digest(bytes);
        let temp = tempdir().unwrap();
        let root = temp.path();
        let cached = root.join(&policy.hub.download_file);
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, bytes).unwrap();
        let staging =
            staging_directory(&root.join("OpenWF-Core/Services"), "hub", "test-job").unwrap();
        stage_direct_executable(&policy.hub, &cached, &staging.path).unwrap();
        assert!(!service_installed(&policy, root, ServiceId::Hub));
        let target = root.join(&policy.hub.destination);
        std::fs::rename(&staging.path, &target).unwrap();
        drop(staging);
        assert!(regular_file(&target.join(&policy.hub.executable)));
        assert!(service_installed(&policy, root, ServiceId::Hub));
        assert!(
            !root
                .join("OpenWF-Core/Services/.installing-hub-test-job")
                .exists()
        );

        std::fs::write(&cached, b"tampered after download").unwrap();
        let staged_bad =
            staging_directory(&root.join("OpenWF-Core/Services"), "hub", "bad-job").unwrap();
        stage_direct_executable(&policy.hub, &cached, &staged_bad.path).unwrap();
        assert_ne!(
            super::hash_file(&staged_bad.path.join(&policy.hub.executable)).unwrap(),
            policy.hub.executable_sha256
        );
        let staged_bad_path = staged_bad.path.clone();
        drop(staged_bad);
        assert!(
            !staged_bad_path.exists(),
            "unactivated staging is cleaned up"
        );
    }

    #[test]
    fn chat_certificates_are_staged_for_sns_and_existing_complete_pair_is_preserved() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let service_dir = root.join("OpenWF-Core/Services/warframe-irc-server");
        std::fs::create_dir_all(service_dir.join("cert")).unwrap();
        std::fs::write(service_dir.join("cert/cert.pem"), b"certificate").unwrap();
        std::fs::write(service_dir.join("cert/key.pem"), b"key").unwrap();
        ensure_chat_certificates(root, &service_dir).unwrap();
        let server_cert = root.join("OpenWF-Core/SpaceNinjaServer/cert");
        assert_eq!(
            std::fs::read(server_cert.join("cert.pem")).unwrap(),
            b"certificate"
        );
        assert_eq!(std::fs::read(server_cert.join("key.pem")).unwrap(), b"key");
        assert!(ensure_chat_certificates(root, &service_dir).is_ok());
        std::fs::remove_file(server_cert.join("key.pem")).unwrap();
        assert_eq!(
            ensure_chat_certificates(root, &service_dir)
                .expect_err("incomplete pre-existing cert folder is never overwritten")
                .code,
            "chat_certificate_location_conflict"
        );
    }

    #[test]
    fn stripped_archive_staging_requires_one_expected_root_with_served_data() {
        let policy = OptionalServicesPolicy::load().unwrap();
        let temp = tempdir().unwrap();
        let staging = staging_directory(temp.path(), "stripped-assets", "root-test").unwrap();
        let inner = staging.path.join(&policy.stripped_assets.archive_root);
        std::fs::create_dir_all(inner.join("0/Lotus")).unwrap();
        std::fs::write(inner.join("0/Lotus/asset.bin"), b"asset").unwrap();
        assert_eq!(
            find_stripped_archive_root(&staging.path, &policy.stripped_assets.archive_root),
            Some(inner.clone())
        );
        std::fs::write(staging.path.join("unexpected.txt"), b"extra").unwrap();
        assert_eq!(
            find_stripped_archive_root(&staging.path, &policy.stripped_assets.archive_root),
            None
        );
    }

    #[test]
    fn stripped_assets_preflight_includes_download_extraction_and_structured_shortfall() {
        let policy = OptionalServicesPolicy::load().unwrap();
        let archive = policy.stripped_assets.size_bytes;
        let required = stripped_assets_required_bytes(archive);
        assert!(archive >= 595_000_000);
        assert_eq!(
            required,
            archive * 3 + STRIPPED_ASSETS_STAGING_HEADROOM_BYTES
        );
        let root = std::path::Path::new(r"C:\OpenWFTest");
        assert!(stripped_assets_space_error(root, required, required).is_none());
        let error = stripped_assets_space_error(root, required, required - 1)
            .expect("one byte short must fail preflight");
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        let detail = error.detail.as_deref().unwrap();
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains(r"root=C:\OpenWFTest"));
        assert!(error.message.contains("download and extracted staging"));
    }
}
