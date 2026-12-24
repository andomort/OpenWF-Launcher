//! Self-bootstrapping portable runtime provisioning.
//!
//! Every upstream archive is pinned by URL, byte size and SHA-256. Downloads
//! use the unified resumable downloader under
//! `<root>\Launcher\cache\runtime-download`; extraction, npm dependency
//! installation and manifest sealing happen in a fresh
//! `<root>\Launcher\work\runtime` miniature root. The caller activates that
//! completed tree only after verification, with the previous runtime
//! quarantined first.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::CREATE_NO_WINDOW;
use crate::cancel::CancelFlag;
use crate::download::{DownloadRequest, download};
use crate::jobs::JobHandle;
use crate::layout::LauncherLayout;
use crate::log_rotation::{RotatingLog, pump_reader_to_log, wait_for_pump};
use crate::process_job::ProcessJob;
use crate::runtime_manifest::{RUNTIME_MANIFEST_SCHEMA_VERSION, RuntimeComponent, RuntimeManifest};
use crate::session_service::SessionCommandError;
use crate::toolchain::{
    DownloadPolicy, ToolchainPolicy, is_safe_relative_path, load_toolchain_policy,
};

const BOOTSTRAP_JSON: &str = include_str!("../resources/runtime-bootstrap.json");
const WORKER_RUN: &str = include_str!("../../worker/src/run-mango.js");
const WORKER_COMMAND: &str = include_str!("../../worker/src/mango-command.js");
const WORKER_PACKAGE: &str = include_str!("../../worker/package.json");
const WORKER_LOCK: &str = include_str!("../../worker/package-lock.json");
const PROJECT_LICENSE: &str = include_str!("../../../LICENSE");
const MONGO_DOWNLOAD_SCRIPT_TEMPLATE: &str = r#"
const path = require('node:path');
const { MongoBinary } = require('mongodb-memory-server-core/lib/util/MongoBinary');
MongoBinary.getPath({
  version: '__VERSION__',
  downloadDir: path.resolve(process.env.OPENWF_MONGODB_CACHE),
  platform: 'win32',
  arch: 'x64',
}).then((resolved) => console.log('OPENWF_MONGOD_PATH=' + resolved))
  .catch((error) => { console.error(error); process.exit(1); });
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeBootstrapConfig {
    pub schema_version: u32,
    pub node: NodeBootstrap,
    pub space_ninja_server: ServerBootstrap,
    pub mongo_db: MongoBootstrap,
    pub acquisition_worker: WorkerBootstrap,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct NodeBootstrap {
    pub version: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub destination: String,
    pub executable_sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ServerBootstrap {
    pub commit: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub destination: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MongoBootstrap {
    pub version: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WorkerBootstrap {
    pub package_version: String,
    pub mango_version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedArchive {
    pub component: String,
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub(crate) struct BootstrapStage {
    /// Temporary miniature launcher root. It mirrors the real root layout so
    /// the schema-2 manifest can be verified before activation.
    pub root: PathBuf,
    /// Staged `Launcher\runtime` tree (Node, acquisition worker, notices).
    pub runtime: PathBuf,
    /// Staged `OpenWF-Core\SpaceNinjaServer` tree.
    pub server: PathBuf,
    /// Staged `Launcher\tools` tree.
    pub tools: PathBuf,
    /// Staged `OpenWF-Core\Bootstrapper` tree.
    pub bootstrapper: PathBuf,
    /// Staged `Launcher\runtime\notices` tree.
    pub notices: PathBuf,
    pub archives: Vec<VerifiedArchive>,
}

pub(crate) fn load_bootstrap_config() -> Result<RuntimeBootstrapConfig, String> {
    let config: RuntimeBootstrapConfig = serde_json::from_str(BOOTSTRAP_JSON).map_err(|error| {
        format!("The bundled runtime bootstrap policy is invalid JSON: {error}")
    })?;
    if config.schema_version != 1 {
        return Err(format!(
            "Unsupported runtime bootstrap policy schema {}.",
            config.schema_version
        ));
    }
    validate_download(
        "Node.js",
        &config.node.url,
        config.node.size_bytes,
        &config.node.sha256,
        &config.node.destination,
    )?;
    validate_sha256("Node.js executable", &config.node.executable_sha256)?;
    if config.node.version.is_empty() {
        return Err("Node.js version must not be empty.".to_owned());
    }
    validate_download(
        "SpaceNinjaServer",
        &config.space_ninja_server.url,
        config.space_ninja_server.size_bytes,
        &config.space_ninja_server.sha256,
        &config.space_ninja_server.destination,
    )?;
    if config.space_ninja_server.commit.len() != 40
        || !config
            .space_ninja_server
            .commit
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("SpaceNinjaServer commit must be a 40-character SHA-1 revision.".to_owned());
    }
    if config.mongo_db.version.is_empty()
        || !is_safe_relative_path(&config.mongo_db.relative_path)
        || config.mongo_db.size_bytes == 0
    {
        return Err("MongoDB bootstrap metadata is invalid.".to_owned());
    }
    validate_sha256("MongoDB", &config.mongo_db.sha256)?;
    if config.acquisition_worker.package_version.is_empty()
        || config.acquisition_worker.mango_version.is_empty()
    {
        return Err("Acquisition worker versions must not be empty.".to_owned());
    }
    Ok(config)
}

fn validate_download(
    label: &str,
    url: &str,
    size_bytes: u64,
    sha256: &str,
    destination: &str,
) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(url).map_err(|error| format!("{label} URL is invalid: {error}"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(format!("{label} URL must be an absolute HTTPS address."));
    }
    if size_bytes == 0 {
        return Err(format!("{label} must have a positive declared byte size."));
    }
    validate_sha256(label, sha256)?;
    if !is_safe_relative_path(destination) {
        return Err(format!(
            "{label} download destination must be a safe cache-relative path."
        ));
    }
    Ok(())
}

fn validate_sha256(label: &str, digest: &str) -> Result<(), String> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{label} SHA-256 must have 64 hexadecimal characters."
        ));
    }
    Ok(())
}

fn cancelled() -> SessionCommandError {
    SessionCommandError::new(
        "runtime_setup_cancelled",
        "Runtime setup was paused or stopped. Verified downloads and partial files were kept for resume.",
        true,
    )
}

fn failure(code: &str, message: impl Into<String>, retryable: bool) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn ensure_not_cancelled(cancel: &CancelFlag) -> Result<(), SessionCommandError> {
    if cancel.is_requested() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    crate::file_ops::sha256_file(path).map_err(|error| error.to_string())
}

pub(crate) fn verify_sha256(path: &Path, expected: &str, label: &str) -> Result<(), String> {
    let actual = sha256_file(path).map_err(|error| format!("read {label}: {error}"))?;
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(format!(
            "{label} failed SHA-256 verification (expected {}, got {actual})",
            expected.to_ascii_lowercase()
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire(
    _root: &Path,
    component: &str,
    label: &str,
    phase: &str,
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
    destination: &Path,
    handle: &JobHandle,
    cancel: &CancelFlag,
) -> Result<VerifiedArchive, SessionCommandError> {
    ensure_not_cancelled(cancel)?;
    let message = format!("Downloading {label}");
    handle.update(phase, message.clone(), Some(0), Some(expected_size));
    let request = DownloadRequest {
        url: url.to_owned(),
        destination: destination.to_owned(),
        expected_size: Some(expected_size),
        expected_sha256: Some(expected_sha256.to_owned()),
    };
    let summary = download(&request, Some(cancel), |progress| {
        handle.update(
            phase,
            message.clone(),
            Some(progress.bytes_done),
            progress.bytes_total,
        );
    })
    .await
    .map_err(|error| {
        if error.is_cancelled() {
            cancelled()
        } else {
            SessionCommandError {
                code: "runtime_download_failed".to_owned(),
                message: format!("Could not download {label}: {error}"),
                detail: Some(format!("{} ({})", error.code, url)),
                retryable: error.retryable,
                requires_elevation: false,
                port_conflict: None,
                missing_prerequisites: None,
            }
        }
    })?;
    ensure_not_cancelled(cancel)?;
    Ok(VerifiedArchive {
        component: component.to_owned(),
        url: summary.url,
        bytes: summary.bytes,
        sha256: summary.sha256,
    })
}

fn hidden_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    command
}

async fn run_hidden(
    mut command: Command,
    cancel: &CancelFlag,
    label: &str,
    log_path: &Path,
) -> Result<(), SessionCommandError> {
    ensure_not_cancelled(cancel)?;
    let log = RotatingLog::open(log_path).map_err(|error| {
        failure(
            "runtime_log_failed",
            format!("Could not open the runtime bootstrap log: {error}"),
            true,
        )
    })?;
    let log = Arc::new(Mutex::new(log));
    {
        let mut writer = log.lock().map_err(|_| {
            failure(
                "runtime_log_failed",
                "The runtime log lock was poisoned.",
                true,
            )
        })?;
        let _ = writer.write_line(&format!("[openwf] {label}"));
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let job = ProcessJob::kill_on_close().map_err(|error| {
        failure(
            "runtime_process_failed",
            format!("Could not create process ownership for {label}: {error}"),
            true,
        )
    })?;
    let mut child = command.spawn().map_err(|error| {
        failure(
            "runtime_process_failed",
            format!("Could not start {label}: {error}"),
            true,
        )
    })?;
    let Some(handle) = child.raw_handle() else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(failure(
            "runtime_process_failed",
            format!("{label} had no process handle for ownership."),
            true,
        ));
    };
    if let Err(error) = job.assign(handle) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(failure(
            "runtime_process_failed",
            format!("Could not assign {label} to its process job: {error}"),
            true,
        ));
    }
    let stdout_pump = child
        .stdout
        .take()
        .map(|stdout| tokio::spawn(pump_reader_to_log(stdout, Arc::clone(&log))));
    let stderr_pump = child
        .stderr
        .take()
        .map(|stderr| tokio::spawn(pump_reader_to_log(stderr, Arc::clone(&log))));
    let waited = tokio::select! {
        biased;
        () = cancel.requested() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
        result = child.wait() => Some(result.map_err(|error| {
            failure(
                "runtime_process_failed",
                format!("Could not wait for {label}: {error}"),
                true,
            )
        })),
    };
    drop(job);
    if let Some(task) = stdout_pump {
        wait_for_pump(task).await;
    }
    if let Some(task) = stderr_pump {
        wait_for_pump(task).await;
    }
    let Some(status) = waited else {
        return Err(cancelled());
    };
    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(SessionCommandError {
            code: "runtime_component_setup_failed".to_owned(),
            message: format!("{label} failed with {status}."),
            detail: Some(format!("See {}", log_path.display())),
            retryable: true,
            requires_elevation: false,
            port_conflict: None,
            missing_prerequisites: None,
        })
    }
}

fn windows_tar() -> Result<PathBuf, SessionCommandError> {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let tar = system_root.join("System32").join("tar.exe");
    if !tar.is_file() {
        return Err(failure(
            "runtime_extract_failed",
            "Windows tar.exe is missing; pinned archives could not be extracted.",
            false,
        ));
    }
    Ok(tar)
}

async fn tar_extract(
    archive: &Path,
    destination: &Path,
    cancel: &CancelFlag,
    label: &str,
    log_path: &Path,
) -> Result<(), SessionCommandError> {
    fs::create_dir_all(destination).map_err(|error| {
        failure(
            "runtime_extract_failed",
            format!("Could not create extraction folder for {label}: {error}"),
            true,
        )
    })?;
    let tar = windows_tar()?;
    let mut command = hidden_command(&tar);
    command.arg("-xf").arg(archive).arg("-C").arg(destination);
    run_hidden(command, cancel, label, log_path).await
}

pub(crate) async fn extract_archive_with_tar(
    archive: &Path,
    destination: &Path,
    cancel: &CancelFlag,
    label: &str,
    log_path: &Path,
) -> Result<(), SessionCommandError> {
    tar_extract(archive, destination, cancel, label, log_path).await
}

pub(crate) fn single_extracted_directory(
    extraction: &Path,
    label: &str,
) -> Result<PathBuf, SessionCommandError> {
    let entries: Vec<_> = fs::read_dir(extraction)
        .map_err(|error| {
            failure(
                "runtime_extract_failed",
                format!("Could not inspect {label} extraction: {error}"),
                false,
            )
        })?
        .collect::<Result<_, _>>()
        .map_err(|error| {
            failure(
                "runtime_extract_failed",
                format!("Could not read {label} extraction: {error}"),
                false,
            )
        })?;
    if entries.len() != 1 || !entries[0].path().is_dir() {
        return Err(failure(
            "runtime_archive_layout_invalid",
            format!("{label} did not contain one expected top-level source folder."),
            false,
        ));
    }
    Ok(entries[0].path())
}

fn cache_relative_path(root: &Path, cache_relative: &str) -> Result<PathBuf, SessionCommandError> {
    if !is_safe_relative_path(cache_relative) {
        return Err(failure(
            "runtime_policy_invalid",
            format!("Unsafe cache-relative runtime path: {cache_relative}"),
            false,
        ));
    }
    LauncherLayout::new(root)
        .resolve_cache_relative(cache_relative)
        .map_err(|message| failure("runtime_policy_invalid", message, false))
}

fn tool_download_path(
    root: &Path,
    policy: &DownloadPolicy,
) -> Result<PathBuf, SessionCommandError> {
    let name = Path::new(&policy.destination)
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            failure(
                "runtime_policy_invalid",
                "A setup tool destination has no file name.",
                false,
            )
        })?;
    Ok(LauncherLayout::new(root)
        .runtime_download_cache_dir()
        .join(name))
}

fn seven_zip_extract_args(
    archive: &Path,
    destination: &Path,
    executable_file_name: &str,
    library_file_name: &str,
) -> Vec<String> {
    vec![
        "x".to_owned(),
        archive.to_string_lossy().into_owned(),
        format!("-o{}", destination.display()),
        "-y".to_owned(),
        "-bb0".to_owned(),
        executable_file_name.to_owned(),
        library_file_name.to_owned(),
        "License.txt".to_owned(),
    ]
}

fn stage_root_path(
    stage: &BootstrapStage,
    root_relative: &str,
) -> Result<PathBuf, SessionCommandError> {
    crate::layout::resolve_relative_within(&stage.root, root_relative, "staged runtime")
        .map_err(|message| failure("runtime_policy_invalid", message, false))
}

async fn copy_verified_file(
    source: PathBuf,
    destination: PathBuf,
    expected_sha256: String,
    label: &'static str,
    cancel: CancelFlag,
) -> Result<(), SessionCommandError> {
    tokio::task::spawn_blocking(move || {
        ensure_not_cancelled(&cancel)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                failure(
                    "runtime_stage_failed",
                    format!("create {label} folder: {error}"),
                    true,
                )
            })?;
        }
        let copied = fs::copy(&source, &destination).map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!("Could not stage {label}: {error}"),
                true,
            )
        })?;
        let expected_bytes = fs::metadata(&source)
            .map_err(|error| {
                failure(
                    "runtime_stage_failed",
                    format!("inspect {label}: {error}"),
                    true,
                )
            })?
            .len();
        if copied != expected_bytes {
            return Err(failure(
                "runtime_stage_failed",
                format!("Staged {label} size mismatch ({copied} != {expected_bytes})."),
                false,
            ));
        }
        verify_sha256(&destination, &expected_sha256, label)
            .map_err(|error| failure("runtime_component_invalid", error, false))?;
        ensure_not_cancelled(&cancel)
    })
    .await
    .map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Staging task for {label} failed: {error}"),
            true,
        )
    })?
}

pub(crate) fn hidden_npm_environment(
    command: &mut Command,
    root: &Path,
    node_directory: &Path,
) -> Result<(), SessionCommandError> {
    let npm_cache = LauncherLayout::new(root).npm_cache_dir();
    let npm_user_config = npm_cache.join("npmrc");
    let npm_global_config = npm_cache.join("global-npmrc");
    fs::create_dir_all(&npm_cache).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not create the isolated npm cache: {error}"),
            true,
        )
    })?;
    if !npm_user_config.exists() {
        fs::write(&npm_user_config, b"").map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!("Could not initialize isolated npm configuration: {error}"),
                true,
            )
        })?;
    }
    if !npm_global_config.exists() {
        fs::write(&npm_global_config, b"").map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!("Could not initialize isolated npm global configuration: {error}"),
                true,
            )
        })?;
    }
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let path = format!(
        "{};{};{}",
        node_directory.display(),
        system_root.join("System32").display(),
        system_root.display()
    );
    command
        .env("PATH", path)
        .env("npm_config_cache", &npm_cache)
        .env("npm_config_userconfig", &npm_user_config)
        .env("npm_config_globalconfig", &npm_global_config)
        .env("npm_config_update_notifier", "false")
        .env("npm_config_audit", "false")
        .env("npm_config_fund", "false")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH");
    Ok(())
}

pub(crate) async fn run_npm_ci(
    root: &Path,
    node_executable: &Path,
    npm_cli: &Path,
    package_directory: &Path,
    cancel: &CancelFlag,
    label: &str,
    log_path: &Path,
) -> Result<(), SessionCommandError> {
    let mut command = hidden_command(node_executable);
    command
        .arg(npm_cli)
        .args(["ci", "--omit=dev", "--no-audit", "--no-fund"])
        .current_dir(package_directory);
    hidden_npm_environment(
        &mut command,
        root,
        node_executable.parent().ok_or_else(|| {
            failure(
                "runtime_stage_failed",
                "Portable Node has no parent directory.",
                false,
            )
        })?,
    )?;
    run_hidden(command, cancel, label, log_path).await
}

pub(crate) fn write_local_server_config(server: &Path) -> Result<(), SessionCommandError> {
    let vanilla = server.join("config-vanilla.json");
    let bytes = fs::read(&vanilla).map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("Could not read SpaceNinjaServer's vanilla config: {error}"),
            false,
        )
    })?;
    let mut config: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("SpaceNinjaServer's vanilla config is invalid: {error}"),
            false,
        )
    })?;
    let object = config.as_object_mut().ok_or_else(|| {
        failure(
            "runtime_component_invalid",
            "SpaceNinjaServer's vanilla config is not an object.",
            false,
        )
    })?;
    object.insert("bindAddress".to_owned(), "127.0.0.1".into());
    object.insert("myAddress".to_owned(), "localhost".into());
    object.insert("skipTutorial".to_owned(), true.into());
    let logger = object
        .entry("logger")
        .or_insert_with(|| serde_json::json!({}));
    if let Some(logger) = logger.as_object_mut() {
        logger.insert("consoleLevel".to_owned(), "info".into());
    }
    let mut encoded = serde_json::to_vec_pretty(&config).map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("Could not serialize the local SpaceNinjaServer config: {error}"),
            false,
        )
    })?;
    encoded.push(b'\n');
    fs::write(server.join("config.json"), encoded).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not write the local SpaceNinjaServer config: {error}"),
            false,
        )
    })
}

fn read_package_version(path: &Path, label: &str) -> Result<String, SessionCommandError> {
    let bytes = fs::read(path).map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("Could not read {label} package metadata: {error}"),
            false,
        )
    })?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("{label} package metadata is invalid: {error}"),
            false,
        )
    })?;
    value
        .get("version")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            failure(
                "runtime_component_invalid",
                format!("{label} package metadata has no version."),
                false,
            )
        })
}

fn stage_embedded_worker(worker: &Path) -> Result<(), SessionCommandError> {
    fs::create_dir_all(worker.join("src")).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not create the acquisition worker folder: {error}"),
            true,
        )
    })?;
    for (relative, content) in [
        (r"src\run-mango.js", WORKER_RUN),
        (r"src\mango-command.js", WORKER_COMMAND),
        ("package.json", WORKER_PACKAGE),
        ("package-lock.json", WORKER_LOCK),
    ] {
        fs::write(worker.join(relative), content).map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!("Could not write embedded worker file {relative}: {error}"),
                true,
            )
        })?;
    }
    Ok(())
}

fn ensure_final_worker(worker: &Path, expected: &str) -> Result<(), SessionCommandError> {
    let package = worker
        .join("node_modules")
        .join("steam-manifest-tools")
        .join("package.json");
    let installed = read_package_version(&package, "steam-manifest-tools")?;
    if installed != expected {
        return Err(failure(
            "runtime_component_invalid",
            format!(
                "Acquisition worker installed steam-manifest-tools {installed}, expected {expected}."
            ),
            false,
        ));
    }
    if !worker
        .join("node_modules")
        .join("steam-manifest-tools")
        .join("mango.js")
        .is_file()
    {
        return Err(failure(
            "runtime_component_invalid",
            "Acquisition worker dependency is missing its official Mango entry point.",
            false,
        ));
    }
    Ok(())
}

fn copy_mongodb_cache_to_stage(
    cached: &Path,
    staged: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    fn discard_corrupt_cache(cached: &Path, message: String) -> String {
        match fs::remove_file(cached) {
            Ok(()) => format!(
                "{message} The corrupt cached copy was removed so a retry can download it again."
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => message,
            Err(error) => format!(
                "{message} The corrupt cached copy could not be removed ({}): {error}",
                cached.display()
            ),
        }
    }

    let metadata =
        fs::metadata(cached).map_err(|error| format!("inspect cached MongoDB binary: {error}"))?;
    if !metadata.is_file() || metadata.len() != expected_size {
        let reason = format!(
            "Cached MongoDB binary size is {}, expected {expected_size}.",
            metadata.len()
        );
        return if metadata.is_file() {
            Err(discard_corrupt_cache(cached, reason))
        } else {
            Err(format!(
                "Cached MongoDB path {} is not a regular file.",
                cached.display()
            ))
        };
    }
    if let Err(error) = verify_sha256(cached, expected_sha256, "MongoDB") {
        return Err(discard_corrupt_cache(cached, error));
    }
    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create MongoDB cache folder: {error}"))?;
    }
    let copied =
        fs::copy(cached, staged).map_err(|error| format!("copy MongoDB into runtime: {error}"))?;
    if copied != expected_size {
        return Err(format!(
            "Copied MongoDB binary size is {copied}, expected {expected_size}."
        ));
    }
    verify_sha256(staged, expected_sha256, "staged MongoDB")?;
    Ok(())
}

#[derive(Debug, Clone)]
struct RuntimeIdentity<'a> {
    node_version: &'a str,
    server_commit: &'a str,
    mongo_version: &'a str,
    mongo_relative: &'a str,
    worker_version: &'a str,
    mango_version: &'a str,
}

impl RuntimeBootstrapConfig {
    fn identity(&self) -> RuntimeIdentity<'_> {
        RuntimeIdentity {
            node_version: &self.node.version,
            server_commit: &self.space_ninja_server.commit,
            mongo_version: &self.mongo_db.version,
            mongo_relative: &self.mongo_db.relative_path,
            worker_version: &self.acquisition_worker.package_version,
            mango_version: &self.acquisition_worker.mango_version,
        }
    }
}

/// Seal the actual staged files into a schema-2 runtime manifest whose
/// component paths are relative to the miniature launcher root. Digests are
/// computed from those bytes rather than copied from upstream archive pins.
pub(crate) fn write_runtime_manifest(
    stage_root: &Path,
    config: &RuntimeBootstrapConfig,
) -> Result<RuntimeManifest, String> {
    let layout = LauncherLayout::new(stage_root);
    let identity = config.identity();
    let worker_version = format!(
        "openwf-acquisition-worker@{}+mango@{}",
        identity.worker_version, identity.mango_version
    );
    let entries: Vec<(&str, String, PathBuf)> = vec![
        ("node", identity.node_version.to_owned(), layout.node_exe()),
        (
            "spaceNinjaServerEntry",
            format!("SpaceNinjaServer@{}", identity.server_commit),
            layout.server_dir().join("src").join("index.ts"),
        ),
        (
            "spaceNinjaServerLock",
            "package-lock-v3".to_owned(),
            layout.server_dir().join("package-lock.json"),
        ),
        (
            "spaceNinjaServerConfig",
            "local-loopback-bootstrap".to_owned(),
            layout.server_dir().join("config.json"),
        ),
        (
            "mongoDb",
            identity.mongo_version.to_owned(),
            layout
                .server_dir()
                .join(identity.mongo_relative.replace('/', "\\")),
        ),
        (
            "acquisitionWorkerEntry",
            worker_version.clone(),
            layout.acquisition_worker_entry(),
        ),
        (
            "acquisitionWorkerMangoPackage",
            format!("steam-manifest-tools@{}", identity.mango_version),
            layout
                .acquisition_worker_dir()
                .join("node_modules")
                .join("steam-manifest-tools")
                .join("package.json"),
        ),
    ];
    let mut components = Vec::with_capacity(entries.len());
    for (name, version, path) in entries {
        let sha256 = sha256_file(&path).map_err(|error| {
            format!(
                "hash required runtime component {name} at {}: {error}",
                path.display()
            )
        })?;
        let relative = path
            .strip_prefix(stage_root)
            .map_err(|_| format!("staged runtime component {name} is outside its root"))?
            .to_string_lossy()
            .replace('/', "\\");
        components.push(RuntimeComponent {
            name: name.to_owned(),
            version,
            path: relative,
            sha256,
        });
    }
    let manifest = RuntimeManifest {
        schema_version: RUNTIME_MANIFEST_SCHEMA_VERSION,
        components,
    };
    let mut encoded = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("serialize runtime manifest: {error}"))?;
    encoded.push(b'\n');
    if let Some(parent) = layout.runtime_manifest_file().parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create runtime folder for manifest: {error}"))?;
    }
    fs::write(layout.runtime_manifest_file(), encoded)
        .map_err(|error| format!("write runtime manifest: {error}"))?;
    Ok(manifest)
}

fn verify_staged_tools(stage: &BootstrapStage, policy: &ToolchainPolicy) -> Result<(), String> {
    let seven_zip = &policy.seven_zip;
    let tool_root =
        stage_root_path(stage, &seven_zip.extract_directory).map_err(|error| error.message)?;
    verify_sha256(
        &tool_root.join(&seven_zip.executable.file_name),
        &seven_zip.executable.sha256,
        "staged 7-Zip executable",
    )?;
    verify_sha256(
        &tool_root.join(&seven_zip.library.file_name),
        &seven_zip.library.sha256,
        "staged 7-Zip library",
    )?;
    let sideload =
        stage_root_path(stage, &policy.sideloadify.destination).map_err(|error| error.message)?;
    verify_sha256(
        &sideload,
        &policy.sideloadify.sha256,
        "staged Sideloadify executable",
    )?;
    let bootstrapper =
        stage_root_path(stage, &policy.bootstrapper.destination).map_err(|error| error.message)?;
    verify_sha256(
        &bootstrapper,
        &policy.bootstrapper.sha256,
        "staged OpenWF Bootstrapper",
    )?;
    let wimlib_root =
        stage_root_path(stage, &policy.wimlib.extract_directory).map_err(|error| error.message)?;
    verify_sha256(
        &wimlib_root.join(&policy.wimlib.executable.file_name),
        &policy.wimlib.executable.sha256,
        "staged wimlib executable",
    )?;
    verify_sha256(
        &wimlib_root.join(&policy.wimlib.library.file_name),
        &policy.wimlib.library.sha256,
        "staged wimlib library",
    )?;
    Ok(())
}

fn safe_file_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '@' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn declared_license(package: &serde_json::Value) -> String {
    match package.get("license") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Object(object)) => object
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

fn license_files_for_package(directory: &Path, declared: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_uppercase();
            if entry.path().is_file()
                && ["LICENSE", "LICENCE", "COPYING", "NOTICE", "AUTHORS"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            {
                files.push(entry.path());
            }
        }
    }
    for nested in ["LICENSES", "licenses"] {
        let subdir = directory.join(nested);
        if let Ok(entries) = fs::read_dir(&subdir) {
            for entry in entries.flatten() {
                if entry.path().is_file() {
                    files.push(entry.path());
                }
            }
        }
    }
    if let Some(reference) = declared.strip_prefix("SEE LICENSE IN ") {
        let relative = Path::new(reference.trim());
        let safe = !relative.is_absolute()
            && relative
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if safe && directory.join(relative).is_file() {
            files.push(directory.join(relative));
        }
    }
    files.sort();
    files.dedup();
    files
}

fn collect_package_json(directory: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() && entry.file_name() == "package.json" {
            output.push(path);
        } else if file_type.is_dir() && entry.file_name() != ".cache" {
            collect_package_json(&path, output);
        }
    }
}

fn generate_notice_inventory(
    root: &Path,
    stage: &BootstrapStage,
    manifest: &RuntimeManifest,
    toolchain: &ToolchainPolicy,
) -> Result<(), String> {
    let licenses = stage.notices.join("licenses");
    fs::create_dir_all(&licenses)
        .map_err(|error| format!("create notice licenses folder: {error}"))?;
    let mut copied = HashSet::new();
    let mut dependency_records = Vec::new();
    let mut unresolved = Vec::new();

    for (component, modules) in [
        ("spaceNinjaServer", stage.server.join("node_modules")),
        (
            "acquisitionWorker",
            stage
                .runtime
                .join("acquisition")
                .join("worker")
                .join("node_modules"),
        ),
    ] {
        let mut package_files = Vec::new();
        collect_package_json(&modules, &mut package_files);
        package_files.sort();
        for package_file in package_files {
            let Ok(bytes) = fs::read(&package_file) else {
                continue;
            };
            let Ok(package) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                continue;
            };
            let Some(name) = package.get("name").and_then(|value| value.as_str()) else {
                continue;
            };
            let Some(version) = package.get("version").and_then(|value| value.as_str()) else {
                continue;
            };
            let directory = package_file.parent().unwrap_or(&modules);
            let declared = declared_license(&package);
            let files = license_files_for_package(directory, &declared);
            let mut record_files = Vec::new();
            let package_key = format!(
                "{}@{}",
                safe_file_component(name),
                safe_file_component(version)
            );
            for file in &files {
                let Some(file_name) = file.file_name().and_then(|value| value.to_str()) else {
                    continue;
                };
                let relative = format!(
                    "licenses/{component}/{package_key}/{}",
                    safe_file_component(file_name)
                );
                if copied.insert(relative.clone()) {
                    let target = stage.notices.join(&relative);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|error| format!("create notice folder: {error}"))?;
                    }
                    fs::copy(file, target).map_err(|error| format!("copy notice text: {error}"))?;
                }
                record_files.push(relative);
            }
            let package_relative = package_file
                .strip_prefix(&stage.root)
                .unwrap_or(&package_file)
                .to_string_lossy()
                .replace('\\', "/");
            dependency_records.push(serde_json::json!({
                "component": component,
                "name": name,
                "version": version,
                "declaredLicense": declared,
                "packageJson": package_relative,
                "licenseFiles": record_files,
            }));
            if declared.is_empty() {
                unresolved.push(serde_json::json!({
                    "component": component,
                    "name": name,
                    "version": version,
                    "reason": "package metadata has no license field",
                }));
            }
            if record_files.is_empty() {
                unresolved.push(serde_json::json!({
                    "component": component,
                    "name": name,
                    "version": version,
                    "reason": "no license/notice text found beside installed package",
                }));
            }
        }
    }

    let manifest_bytes = fs::read(stage.runtime.join("manifest.json"))
        .map_err(|error| format!("read sealed runtime manifest: {error}"))?;
    let manifest_sha = format!("{:x}", Sha256::digest(&manifest_bytes));
    let packaged = vec![
        serde_json::json!({
            "name": "Node.js",
            "version": manifest.components.iter().find(|item| item.name == "node").map(|item| item.version.clone()).unwrap_or_default(),
            "path": "Launcher/runtime/node/node.exe",
            "sha256": manifest.components.iter().find(|item| item.name == "node").map(|item| item.sha256.clone()),
            "licenseStatus": if stage.runtime.join("node").join("LICENSE").is_file() { "present" } else { "missing" },
            "notes": "Portable Node.js Windows x64 runtime extracted from the pinned official archive."
        }),
        serde_json::json!({
            "name": "SpaceNinjaServer",
            "version": manifest.components.iter().find(|item| item.name == "spaceNinjaServerEntry").map(|item| item.version.clone()).unwrap_or_default(),
            "path": "OpenWF-Core/SpaceNinjaServer/src/index.ts",
            "sha256": manifest.components.iter().find(|item| item.name == "spaceNinjaServerEntry").map(|item| item.sha256.clone()),
            "licenseStatus": "present-review-required",
            "notes": "Bundled LICENSE is AGPL-3.0 plus Commons Clause. Redistribution and source-offer obligations require review."
        }),
        serde_json::json!({
            "name": "MongoDB embedded binary",
            "version": manifest.components.iter().find(|item| item.name == "mongoDb").map(|item| item.version.clone()).unwrap_or_default(),
            "path": "OpenWF-Core/SpaceNinjaServer/node_modules/.cache/mongod-x64-win32-7.0.34.exe",
            "sha256": manifest.components.iter().find(|item| item.name == "mongoDb").map(|item| item.sha256.clone()),
            "licenseStatus": if stage.server.join("node_modules/.cache/mongod-LICENSE.txt").is_file() { "present-review-required" } else { "missing" },
            "notes": "Binary fetched by mongodb-memory-server-core. The wrapper license is not evidence of a license for the MongoDB server binary."
        }),
        serde_json::json!({
            "name": "OpenWF acquisition worker",
            "version": "0.1.0",
            "path": "Launcher/runtime/acquisition/worker/src/run-mango.js",
            "sha256": manifest.components.iter().find(|item| item.name == "acquisitionWorkerEntry").map(|item| item.sha256.clone()),
            "licenseStatus": if stage.runtime.join("LICENSE").is_file() { "present-project-license" } else { "missing" },
            "notes": "Thin project wrapper embeds src/run-mango.js and src/mango-command.js; project LICENSE is staged at Launcher/runtime/LICENSE."
        }),
        serde_json::json!({
            "name": "steam-manifest-tools",
            "version": "0.1.14",
            "path": "Launcher/runtime/acquisition/worker/node_modules/steam-manifest-tools/package.json",
            "sha256": manifest.components.iter().find(|item| item.name == "acquisitionWorkerMangoPackage").map(|item| item.sha256.clone()),
            "licenseStatus": "review-required",
            "notes": "Pinned dependency metadata has no license field; upstream grant is not established by this inventory."
        }),
        serde_json::json!({
            "name": "7-Zip",
            "version": "26.06-pinned",
            "path": "Launcher/tools/7z/7z.exe",
            "sha256": toolchain.seven_zip.executable.sha256.to_ascii_lowercase(),
            "licenseStatus": if stage.tools.join("7z").join("License.txt").is_file() { "present-review-required" } else { "missing" },
            "notes": "7-Zip License.txt accompanies the executable extracted from the pinned official package."
        }),
        serde_json::json!({
            "name": "Sideloadify CLI",
            "version": "1.1.0-pinned",
            "path": "Launcher/tools/sideloadify/sideloadify-cli.exe",
            "sha256": toolchain.sideloadify.sha256.to_ascii_lowercase(),
            "licenseStatus": "review-required",
            "notes": "No license file accompanies this pinned official binary."
        }),
        serde_json::json!({
            "name": "OpenWF Bootstrapper",
            "version": "0.14.2-pinned",
            "path": "OpenWF-Core/Bootstrapper/dwmapi.dll",
            "sha256": toolchain.bootstrapper.sha256.to_ascii_lowercase(),
            "licenseStatus": "review-required",
            "notes": "No license file accompanies this pinned official binary."
        }),
    ];
    for item in &packaged {
        if item["licenseStatus"] == "missing" || item["licenseStatus"] == "review-required" {
            unresolved.push(serde_json::json!({
                "component": "runtime",
                "name": item["name"],
                "version": item["version"],
                "reason": format!("{}: {}", item["licenseStatus"].as_str().unwrap_or("missing"), item["notes"].as_str().unwrap_or("")),
            }));
        }
    }
    let inventory = serde_json::json!({
        "schemaVersion": 1,
        "generatedAtUtc": chrono::Utc::now().to_rfc3339(),
        "launcherRoot": root.to_string_lossy(),
        "runtimeManifestSha256": manifest_sha,
        "packagedComponents": packaged,
        "installedDependencyPackageOccurrences": dependency_records.len(),
        "dependencyLicenseTextFilesCopied": copied.len(),
        "unresolvedCount": unresolved.len(),
        "unresolved": unresolved,
        "installedPackages": dependency_records,
    });
    let mut encoded = serde_json::to_vec_pretty(&inventory)
        .map_err(|error| format!("serialize notice inventory: {error}"))?;
    encoded.push(b'\n');
    fs::write(stage.notices.join("notice-inventory.json"), encoded)
        .map_err(|error| format!("write notice inventory: {error}"))?;
    let summary = format!(
        "# Runtime notice inventory (generated)\n\n\
Generated from `{}` at {}.\n\n\
This is a factual inventory, not a determination that redistribution is permitted.\n\n\
Installed dependency package occurrences: **{}**. License/notice text files copied: **{}**. Unresolved items: **{}**.\n\n\
Packaged component metadata and the complete dependency list are recorded in `notice-inventory.json` and `licenses/`.\n",
        root.display(),
        chrono::Utc::now().to_rfc3339(),
        inventory["installedDependencyPackageOccurrences"],
        inventory["dependencyLicenseTextFilesCopied"],
        inventory["unresolvedCount"],
    );
    fs::write(stage.notices.join("NOTICE-INVENTORY.md"), summary)
        .map_err(|error| format!("write notice inventory summary: {error}"))
}

/// Provision all runtime and setup-tool artifacts into a fresh staging tree.
pub(crate) async fn stage_bootstrap_runtime(
    root: &Path,
    handle: &JobHandle,
) -> Result<BootstrapStage, SessionCommandError> {
    let config = load_bootstrap_config().map_err(|error| {
        failure(
            "runtime_policy_invalid",
            format!("The bundled runtime bootstrap policy is unusable: {error}"),
            false,
        )
    })?;
    let toolchain = load_toolchain_policy().map_err(|error| {
        failure(
            "runtime_policy_invalid",
            format!("The bundled setup-tool policy is unusable: {error}"),
            false,
        )
    })?;
    let cancel = handle.cancel_flag();
    ensure_not_cancelled(&cancel)?;
    let root_layout = LauncherLayout::new(root);
    let stage_root = root_layout.work_runtime_dir();
    if stage_root.exists() {
        fs::remove_dir_all(&stage_root).map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!(
                    "Could not clear the previous incomplete bootstrap staging folder: {error}"
                ),
                true,
            )
        })?;
    }
    let stage_layout = LauncherLayout::new(&stage_root);
    let runtime = stage_layout.runtime_dir();
    let server = stage_layout.server_dir();
    let tools = stage_layout.tools_dir();
    let bootstrapper = stage_layout.bootstrapper_dir();
    let notices = stage_layout.notices_dir();
    for directory in [&runtime, &server, &tools, &bootstrapper, &notices] {
        fs::create_dir_all(directory).map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!(
                    "Could not create bootstrap staging folder {}: {error}",
                    directory.display()
                ),
                true,
            )
        })?;
    }
    let log_path = root_layout.bootstrap_log_file();
    let mut archives = Vec::new();
    let mut stage = BootstrapStage {
        root: stage_root.clone(),
        runtime: runtime.clone(),
        server: server.clone(),
        tools: tools.clone(),
        bootstrapper: bootstrapper.clone(),
        notices: notices.clone(),
        archives: Vec::new(),
    };

    // 1. Portable Node.js x64 LTS/current ZIP via the official checksum pin.
    let node_archive = cache_relative_path(root, &config.node.destination)?;
    archives.push(
        acquire(
            root,
            "node",
            &format!("Node.js {}", config.node.version),
            "acquiring_node",
            &config.node.url,
            config.node.size_bytes,
            &config.node.sha256,
            &node_archive,
            handle,
            &cancel,
        )
        .await?,
    );
    handle.update(
        "extracting_node",
        format!("Extracting Node.js {}", config.node.version),
        None,
        None,
    );
    let node_extract = stage_root.join("extract-node");
    tar_extract(
        &node_archive,
        &node_extract,
        &cancel,
        "extracting Node.js",
        &log_path,
    )
    .await?;
    let node_directory = single_extracted_directory(&node_extract, "Node.js")?;
    let staged_node_directory = runtime.join("node");
    fs::rename(&node_directory, &staged_node_directory).map_err(|error| {
        failure(
            "runtime_extract_failed",
            format!("Could not move extracted Node.js into staging: {error}"),
            true,
        )
    })?;
    let node_executable = staged_node_directory.join("node.exe");
    ensure_not_cancelled(&cancel)?;
    verify_sha256(
        &node_executable,
        &config.node.executable_sha256,
        "extracted Node.js executable",
    )
    .map_err(|error| failure("runtime_component_invalid", error, false))?;
    let npm_cli = staged_node_directory
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");
    if !npm_cli.is_file() {
        return Err(failure(
            "runtime_component_invalid",
            "The extracted Node.js archive does not contain npm-cli.js.",
            false,
        ));
    }

    // 2. Real 7z.exe + 7z.dll extracted from the pinned official 7-Zip package.
    let seven_archive = tool_download_path(root, &toolchain.seven_zip.archive)?;
    archives.push(
        acquire(
            root,
            "sevenZip",
            "7-Zip 26.06",
            "acquiring_7zip",
            &toolchain.seven_zip.archive.url,
            toolchain.seven_zip.archive.size_bytes,
            &toolchain.seven_zip.archive.sha256,
            &seven_archive,
            handle,
            &cancel,
        )
        .await?,
    );
    let seven_extractor = tool_download_path(root, &toolchain.seven_zip.bootstrap_extractor)?;
    archives.push(
        acquire(
            root,
            "sevenZipBootstrapExtractor",
            "7-Zip 26.06 bootstrap extractor",
            "acquiring_7zip_extractor",
            &toolchain.seven_zip.bootstrap_extractor.url,
            toolchain.seven_zip.bootstrap_extractor.size_bytes,
            &toolchain.seven_zip.bootstrap_extractor.sha256,
            &seven_extractor,
            handle,
            &cancel,
        )
        .await?,
    );
    handle.update(
        "extracting_7zip",
        "Extracting 7-Zip executable and library",
        None,
        None,
    );
    let seven_extract = stage_root.join("extract-7zip");
    fs::create_dir_all(&seven_extract).map_err(|error| {
        failure(
            "runtime_extract_failed",
            format!("Could not create extraction folder for 7-Zip: {error}"),
            true,
        )
    })?;
    let mut extract_seven = hidden_command(&seven_extractor);
    extract_seven.args(seven_zip_extract_args(
        &seven_archive,
        &seven_extract,
        &toolchain.seven_zip.executable.file_name,
        &toolchain.seven_zip.library.file_name,
    ));
    run_hidden(extract_seven, &cancel, "extracting 7-Zip", &log_path).await?;
    let seven_target = stage_root_path(&stage, &toolchain.seven_zip.extract_directory)?;
    fs::create_dir_all(&seven_target).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not create staged 7-Zip folder: {error}"),
            true,
        )
    })?;
    for name in [
        toolchain.seven_zip.executable.file_name.as_str(),
        toolchain.seven_zip.library.file_name.as_str(),
        "License.txt",
    ] {
        let source = seven_extract.join(name);
        if !source.is_file() {
            return Err(failure(
                "runtime_component_invalid",
                format!("The pinned 7-Zip package is missing {name}."),
                false,
            ));
        }
        fs::copy(&source, seven_target.join(name)).map_err(|error| {
            failure(
                "runtime_stage_failed",
                format!("Could not stage 7-Zip {name}: {error}"),
                true,
            )
        })?;
    }

    // 3. Sideloadify and Bootstrapper from the single toolchain policy.
    for (component, label, phase, policy) in [
        (
            "sideloadify",
            "Sideloadify 1.1.0",
            "acquiring_sideloadify",
            &toolchain.sideloadify,
        ),
        (
            "bootstrapper",
            "OpenWF Bootstrapper 0.14.2",
            "acquiring_bootstrapper",
            &toolchain.bootstrapper,
        ),
    ] {
        let archive = acquire(
            root,
            component,
            label,
            phase,
            &policy.url,
            policy.size_bytes,
            &policy.sha256,
            &tool_download_path(root, policy)?,
            handle,
            &cancel,
        )
        .await?;
        copy_verified_file(
            tool_download_path(root, policy)?,
            stage_root_path(&stage, &policy.destination)?,
            policy.sha256.clone(),
            label,
            cancel.clone(),
        )
        .await?;
        archives.push(archive);
    }

    // 4. wimlib archive via the staged 7-Zip (proves the provisioned tool runs).
    let wimlib_archive = tool_download_path(root, &toolchain.wimlib.archive)?;
    archives.push(
        acquire(
            root,
            "wimlib",
            "wimlib 1.14.5",
            "acquiring_wimlib",
            &toolchain.wimlib.archive.url,
            toolchain.wimlib.archive.size_bytes,
            &toolchain.wimlib.archive.sha256,
            &wimlib_archive,
            handle,
            &cancel,
        )
        .await?,
    );
    handle.update(
        "extracting_wimlib",
        "Extracting wimlib with the staged 7-Zip",
        None,
        None,
    );
    let wimlib_target = stage_root_path(&stage, &toolchain.wimlib.extract_directory)?;
    fs::create_dir_all(&wimlib_target).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not create staged wimlib folder: {error}"),
            true,
        )
    })?;
    let mut extract_wimlib =
        hidden_command(&seven_target.join(&toolchain.seven_zip.executable.file_name));
    extract_wimlib
        .args(["x", "-y"])
        .arg(format!("-o{}", wimlib_target.display()))
        .arg(&wimlib_archive);
    run_hidden(
        extract_wimlib,
        &cancel,
        "extracting wimlib with 7-Zip",
        &log_path,
    )
    .await?;
    ensure_not_cancelled(&cancel)?;
    verify_sha256(
        &wimlib_target.join(&toolchain.wimlib.executable.file_name),
        &toolchain.wimlib.executable.sha256,
        "extracted wimlib executable",
    )
    .map_err(|error| failure("runtime_component_invalid", error, false))?;
    verify_sha256(
        &wimlib_target.join(&toolchain.wimlib.library.file_name),
        &toolchain.wimlib.library.sha256,
        "extracted wimlib library",
    )
    .map_err(|error| failure("runtime_component_invalid", error, false))?;

    // 5. Embedded worker source + pinned npm dependency, installed locally.
    handle.update(
        "installing_worker",
        "Installing the acquisition worker with portable npm",
        None,
        None,
    );
    let worker = runtime.join("acquisition").join("worker");
    stage_embedded_worker(&worker)?;
    fs::write(runtime.join("LICENSE"), PROJECT_LICENSE).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not stage the project license for the worker: {error}"),
            true,
        )
    })?;
    run_npm_ci(
        root,
        &node_executable,
        &npm_cli,
        &worker,
        &cancel,
        "installing acquisition worker dependencies",
        &log_path,
    )
    .await?;
    ensure_final_worker(&worker, &config.acquisition_worker.mango_version)?;

    // 6. Pinned SpaceNinjaServer source + production npm dependencies.
    let sns_archive = cache_relative_path(root, &config.space_ninja_server.destination)?;
    archives.push(
        acquire(
            root,
            "spaceNinjaServer",
            "SpaceNinjaServer source",
            "acquiring_sns",
            &config.space_ninja_server.url,
            config.space_ninja_server.size_bytes,
            &config.space_ninja_server.sha256,
            &sns_archive,
            handle,
            &cancel,
        )
        .await?,
    );
    handle.update(
        "extracting_sns",
        "Extracting SpaceNinjaServer source",
        None,
        None,
    );
    let sns_extract = stage_root.join("extract-sns");
    tar_extract(
        &sns_archive,
        &sns_extract,
        &cancel,
        "extracting SpaceNinjaServer",
        &log_path,
    )
    .await?;
    let sns_source = single_extracted_directory(&sns_extract, "SpaceNinjaServer")?;
    fs::rename(&sns_source, &server).map_err(|error| {
        failure(
            "runtime_extract_failed",
            format!("Could not move SpaceNinjaServer source into staging: {error}"),
            true,
        )
    })?;
    if !server.join("src").join("index.ts").is_file()
        || !server.join("package-lock.json").is_file()
        || !server.join("config-vanilla.json").is_file()
    {
        return Err(failure(
            "runtime_component_invalid",
            "The pinned SpaceNinjaServer archive is missing required source or lock files.",
            false,
        ));
    }
    write_local_server_config(&server)?;
    handle.update(
        "installing_sns",
        "Installing SpaceNinjaServer with portable npm",
        None,
        None,
    );
    run_npm_ci(
        root,
        &node_executable,
        &npm_cli,
        &server,
        &cancel,
        "installing SpaceNinjaServer dependencies",
        &log_path,
    )
    .await?;

    // 7. Trigger the pinned SNS dependency's own MongoDB 7.0.34 download into
    // a resumable launcher cache, verify the exact binary, then stage it where
    // SNS expects `node_modules/.cache/mongod-x64-win32-7.0.34.exe`.
    handle.update(
        "acquiring_mongodb",
        format!("Downloading embedded MongoDB {}", config.mongo_db.version),
        None,
        None,
    );
    let mongodb_cache = root_layout.runtime_download_cache_dir().join("mongodb");
    fs::create_dir_all(&mongodb_cache).map_err(|error| {
        failure(
            "runtime_stage_failed",
            format!("Could not create the MongoDB cache folder: {error}"),
            true,
        )
    })?;
    let mut mongo_command = hidden_command(&node_executable);
    let mongo_script =
        MONGO_DOWNLOAD_SCRIPT_TEMPLATE.replace("__VERSION__", &config.mongo_db.version);
    mongo_command
        .arg("-e")
        .arg(mongo_script)
        .current_dir(&server)
        .env("OPENWF_MONGODB_CACHE", &mongodb_cache);
    // Keep child tools limited to portable Node and Windows system binaries.
    hidden_npm_environment(&mut mongo_command, root, &staged_node_directory)?;
    run_hidden(
        mongo_command,
        &cancel,
        "downloading embedded MongoDB 7.0.34",
        &log_path,
    )
    .await?;
    ensure_not_cancelled(&cancel)?;
    let mongo_name = Path::new(&config.mongo_db.relative_path)
        .file_name()
        .ok_or_else(|| {
            failure(
                "runtime_policy_invalid",
                "MongoDB relative path has no file name.",
                false,
            )
        })?;
    let cached_mongo = mongodb_cache.join(mongo_name);
    let staged_mongo = server.join(&config.mongo_db.relative_path);
    let expected_size = config.mongo_db.size_bytes;
    let expected_sha = config.mongo_db.sha256.clone();
    tokio::task::spawn_blocking(move || {
        copy_mongodb_cache_to_stage(&cached_mongo, &staged_mongo, expected_size, &expected_sha)
    })
    .await
    .map_err(|error| {
        failure(
            "runtime_component_invalid",
            format!("MongoDB staging task failed: {error}"),
            true,
        )
    })?
    .map_err(|error| failure("runtime_component_invalid", error, false))?;

    // 8. Seal all actual component digests, verify the staged runtime, and
    // write a factual third-party inventory before any activation.
    handle.update(
        "verifying_runtime",
        "Verifying pinned runtime components before activation",
        None,
        None,
    );
    stage.archives = archives;
    let config_for_manifest = config.clone();
    let runtime_for_manifest = stage.root.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        write_runtime_manifest(&runtime_for_manifest, &config_for_manifest)
    })
    .await
    .map_err(|error| {
        failure(
            "runtime_manifest_failed",
            format!("Runtime manifest task failed: {error}"),
            true,
        )
    })?
    .map_err(|error| failure("runtime_manifest_failed", error, false))?;
    crate::runtime_manifest::verify_runtime(&stage.root).map_err(|error| {
        failure(
            "runtime_package_invalid",
            format!("The staged runtime did not pass its sealed manifest: {error}"),
            false,
        )
    })?;
    verify_staged_tools(&stage, &toolchain)
        .map_err(|error| failure("runtime_component_invalid", error, false))?;
    let notice_root = root.to_owned();
    let notice_stage = stage.clone();
    let notice_toolchain = toolchain.clone();
    tokio::task::spawn_blocking(move || {
        generate_notice_inventory(&notice_root, &notice_stage, &manifest, &notice_toolchain)
    })
    .await
    .map_err(|error| {
        failure(
            "runtime_notices_failed",
            format!("Notice inventory task failed: {error}"),
            true,
        )
    })?
    .map_err(|error| failure("runtime_notices_failed", error, false))?;
    ensure_not_cancelled(&cancel)?;
    Ok(stage)
}

/// Verify that the downloaded cache contains the artifacts pinned by the
/// embedded policy. Used by tests to check plan generation without network.
#[cfg(test)]
fn planned_archives(
    config: &RuntimeBootstrapConfig,
    toolchain: &ToolchainPolicy,
) -> Vec<VerifiedArchive> {
    vec![
        VerifiedArchive {
            component: "node".to_owned(),
            url: config.node.url.clone(),
            bytes: config.node.size_bytes,
            sha256: config.node.sha256.clone(),
        },
        VerifiedArchive {
            component: "sevenZip".to_owned(),
            url: toolchain.seven_zip.archive.url.clone(),
            bytes: toolchain.seven_zip.archive.size_bytes,
            sha256: toolchain.seven_zip.archive.sha256.clone(),
        },
        VerifiedArchive {
            component: "sevenZipBootstrapExtractor".to_owned(),
            url: toolchain.seven_zip.bootstrap_extractor.url.clone(),
            bytes: toolchain.seven_zip.bootstrap_extractor.size_bytes,
            sha256: toolchain.seven_zip.bootstrap_extractor.sha256.clone(),
        },
        VerifiedArchive {
            component: "sideloadify".to_owned(),
            url: toolchain.sideloadify.url.clone(),
            bytes: toolchain.sideloadify.size_bytes,
            sha256: toolchain.sideloadify.sha256.clone(),
        },
        VerifiedArchive {
            component: "bootstrapper".to_owned(),
            url: toolchain.bootstrapper.url.clone(),
            bytes: toolchain.bootstrapper.size_bytes,
            sha256: toolchain.bootstrapper.sha256.clone(),
        },
        VerifiedArchive {
            component: "wimlib".to_owned(),
            url: toolchain.wimlib.archive.url.clone(),
            bytes: toolchain.wimlib.archive.size_bytes,
            sha256: toolchain.wimlib.archive.sha256.clone(),
        },
        VerifiedArchive {
            component: "spaceNinjaServer".to_owned(),
            url: config.space_ninja_server.url.clone(),
            bytes: config.space_ninja_server.size_bytes,
            sha256: config.space_ninja_server.sha256.clone(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        copy_mongodb_cache_to_stage, load_bootstrap_config, planned_archives,
        seven_zip_extract_args, tool_download_path, write_runtime_manifest,
    };
    use crate::runtime_manifest::verify_runtime;
    use crate::toolchain::load_toolchain_policy;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn bootstrap_policy_and_toolchain_pins_are_complete_and_real_shapes() {
        let config = load_bootstrap_config().expect("valid bootstrap policy");
        let toolchain = load_toolchain_policy().expect("valid toolchain policy");
        assert_eq!(config.node.version, "26.15.1");
        assert_eq!(config.node.size_bytes, 41_382_715);
        assert_eq!(
            config.node.sha256,
            "d2547f11d5f9b9d227c73ae32ce7c47ea9acfdf1fe77421268909c5e0c37de1e"
        );
        assert_eq!(config.space_ninja_server.size_bytes, 3_476_805);
        assert_eq!(config.space_ninja_server.commit.len(), 40);
        assert_eq!(config.mongo_db.version, "7.0.34");
        assert_eq!(config.mongo_db.size_bytes, 65_191_936);
        let plan = planned_archives(&config, &toolchain);
        assert_eq!(plan.len(), 7);
        for archive in &plan {
            assert!(archive.url.starts_with("https://"), "{}", archive.component);
            assert!(archive.bytes > 0, "{}", archive.component);
            assert_eq!(archive.sha256.len(), 64, "{}", archive.component);
            assert!(
                archive.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "{}",
                archive.component
            );
        }
        assert_eq!(
            toolchain.seven_zip.executable.sha256,
            "dc0493429fe28136fcb177a0e77c9875cbb3b0bff5f2f8eeba4df302e98cef76"
        );
        assert_eq!(
            toolchain.seven_zip.library.sha256,
            "500db9eb17f3c21b729ba41dd02ecfe1823da05028c7e4ba129084cc74cc364e"
        );
    }

    #[test]
    fn seven_zip_bootstrap_extractor_plan_and_extraction_arguments_handle_spaces() {
        let config = load_bootstrap_config().expect("valid bootstrap policy");
        let toolchain = load_toolchain_policy().expect("valid toolchain policy");
        let plan = planned_archives(&config, &toolchain);
        let extractor = plan
            .iter()
            .find(|archive| archive.component == "sevenZipBootstrapExtractor")
            .expect("bootstrap extractor is included in the verified archive plan");
        assert_eq!(
            extractor.url,
            "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe"
        );
        assert_eq!(extractor.bytes, 600_064);
        assert_eq!(
            extractor.sha256,
            "e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc"
        );

        let root = std::env::temp_dir().join("OpenWF Games");
        let extractor_path =
            tool_download_path(&root, &toolchain.seven_zip.bootstrap_extractor).unwrap();
        assert_eq!(
            extractor_path,
            root.join(r"Launcher\cache\runtime-download\7zr.exe")
        );
        assert!(!extractor_path.starts_with(root.join(r"Launcher\tools\7z")));
        let archive_path = tool_download_path(&root, &toolchain.seven_zip.archive).unwrap();
        let destination = root.join(r"Launcher\work\runtime\extract-7zip");
        let args = seven_zip_extract_args(
            &archive_path,
            &destination,
            &toolchain.seven_zip.executable.file_name,
            &toolchain.seven_zip.library.file_name,
        );
        assert_eq!(
            args,
            vec![
                "x".to_owned(),
                archive_path.to_string_lossy().into_owned(),
                format!("-o{}", destination.display()),
                "-y".to_owned(),
                "-bb0".to_owned(),
                "7z.exe".to_owned(),
                "7z.dll".to_owned(),
                "License.txt".to_owned(),
            ]
        );
        assert!(args[1].contains("OpenWF Games"));
        assert!(args[2].starts_with("-o"));
        assert!(args[2].contains(r"\OpenWF Games\"));
    }

    #[test]
    fn corrupt_cached_mongodb_is_removed_before_reporting_failure() {
        let temp = tempdir().unwrap();
        let cached = temp.path().join("mongod.exe");
        let staged = temp.path().join("Launcher/runtime").join("mongod.exe");
        fs::write(&cached, b"corrupt-size").unwrap();
        assert!(copy_mongodb_cache_to_stage(&cached, &staged, 1_000, &"0".repeat(64)).is_err());
        assert!(
            !cached.exists(),
            "size-corrupt cache must be discarded for retry"
        );

        fs::write(&cached, b"bad!").unwrap();
        assert!(copy_mongodb_cache_to_stage(&cached, &staged, 4, &"0".repeat(64)).is_err());
        assert!(
            !cached.exists(),
            "hash-corrupt cache must be discarded for retry"
        );
    }

    #[test]
    fn sealed_manifest_hashes_generated_files_and_covers_worker_and_mongo() {
        let config = load_bootstrap_config().unwrap();
        let temp = tempdir().unwrap();
        let stage_root = temp.path();
        for (relative, bytes) in [
            (r"Launcher\runtime\node\node.exe", b"node-bytes".as_slice()),
            (
                r"OpenWF-Core\SpaceNinjaServer\src\index.ts",
                b"server-entry".as_slice(),
            ),
            (
                r"OpenWF-Core\SpaceNinjaServer\package-lock.json",
                b"lock".as_slice(),
            ),
            (
                r"OpenWF-Core\SpaceNinjaServer\config.json",
                b"config".as_slice(),
            ),
            (
                r"OpenWF-Core\SpaceNinjaServer\node_modules\.cache\mongod-x64-win32-7.0.34.exe",
                b"mongo".as_slice(),
            ),
            (
                r"Launcher\runtime\acquisition\worker\src\run-mango.js",
                b"worker".as_slice(),
            ),
            (
                r"Launcher\runtime\acquisition\worker\node_modules\steam-manifest-tools\package.json",
                br#"{"name":"steam-manifest-tools","version":"0.1.14"}"#.as_slice(),
            ),
        ] {
            let path = stage_root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let manifest = write_runtime_manifest(stage_root, &config).unwrap();
        assert_eq!(manifest.components.len(), 7);
        assert_eq!(manifest.schema_version, 2);
        assert!(
            manifest
                .components
                .iter()
                .any(|item| item.name == "acquisitionWorkerEntry")
        );
        assert!(
            manifest
                .components
                .iter()
                .any(|item| item.name == "mongoDb")
        );
        let verified = verify_runtime(stage_root).expect("sealed runtime verifies");
        assert_eq!(verified, manifest);
        // The manifest serializes with camelCase field names consumed by Rust.
        let disk: serde_json::Value = serde_json::from_slice(
            &fs::read(crate::layout::LauncherLayout::new(stage_root).runtime_manifest_file())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(disk["schemaVersion"], 2);
        assert_eq!(disk["components"][0]["name"], "node");
        assert_eq!(
            disk["components"][0]["path"],
            r"Launcher\runtime\node\node.exe"
        );
    }
}
