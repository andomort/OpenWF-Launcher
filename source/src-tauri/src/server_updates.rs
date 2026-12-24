//! Launch-time SpaceNinjaServer commit updates.
//!
//! Only the replaceable `OpenWF-Core\SpaceNinjaServer` tree, its sealed
//! manifest, and the server update state are swapped. Player data, game
//! builds, mods, caches and the preserved server add-ons stay where they are.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::cancel::CancelFlag;
use crate::download::{DownloadRequest, download};
use crate::file_ops::atomic_write;
use crate::layout::LauncherLayout;
use crate::log_rotation::append_line;
use crate::runtime_manifest::{
    RUNTIME_MANIFEST_SCHEMA_VERSION, RuntimeManifest, invalidate_runtime_verification_cache,
    verify_runtime,
};
use crate::runtime_provision::{
    extract_archive_with_tar, run_npm_ci, sha256_file, single_extracted_directory,
    write_local_server_config,
};
use crate::update_models::UpdateOutcome;

const REPO_API: &str = "https://api.github.com/repos/spaceninjaserver/SpaceNinjaServer";
const STATE_SCHEMA: u32 = 1;
const SERVER_ENTRY_VERSION_PREFIX: &str = "SpaceNinjaServer@";
const GITHUB_JSON_RESPONSE_LIMIT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerState {
    pub schema_version: u32,
    pub commit: String,
    #[serde(default)]
    pub previous_commit: Option<String>,
    pub archive_sha256: String,
    pub installed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerCheckRecord {
    pub checked_at: String,
    pub status: String,
    pub message: String,
    pub latest_commit: Option<String>,
}

fn valid_commit(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn normalize_commit(value: &str) -> Result<String, String> {
    let value = value.trim().to_ascii_lowercase();
    if valid_commit(&value) {
        Ok(value)
    } else {
        Err("SpaceNinjaServer revision must be a 40-character SHA-1".to_owned())
    }
}

pub fn state_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).server_update_state_file()
}

fn check_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root)
        .runtime_download_cache_dir()
        .join("server-check.json")
}

fn append_update_log(root: &Path, message: &str) {
    let _ = append_line(
        &LauncherLayout::new(root).updater_log_file(),
        &format!("[{}] {message}", Utc::now().to_rfc3339()),
    );
}

fn save_check(root: &Path, check: &ServerCheckRecord) {
    if let Ok(mut bytes) = serde_json::to_vec_pretty(check) {
        bytes.push(b'\n');
        let _ = atomic_write(&check_path(root), &bytes);
    }
}

pub fn read_server_state(root: &Path) -> Option<ServerState> {
    let bytes = fs::read(state_path(root)).ok()?;
    let state: ServerState = serde_json::from_slice(&bytes).ok()?;
    if state.schema_version != STATE_SCHEMA || normalize_commit(&state.commit).is_err() {
        return None;
    }
    Some(state)
}

pub fn read_server_check(root: &Path) -> Option<ServerCheckRecord> {
    let bytes = fs::read(check_path(root)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn commit_from_manifest(manifest: &RuntimeManifest) -> Option<String> {
    let version = manifest
        .components
        .iter()
        .find(|component| component.name == "spaceNinjaServerEntry")?
        .version
        .strip_prefix(SERVER_ENTRY_VERSION_PREFIX)?;
    normalize_commit(version).ok()
}

/// Installed revision from the sealed runtime manifest, falling back to the
/// update state only when the manifest cannot provide one.
pub fn installed_commit(root: &Path) -> Option<String> {
    let manifest_path = LauncherLayout::new(root).runtime_manifest_file();
    if let Ok(bytes) = fs::read(manifest_path)
        && let Ok(manifest) = serde_json::from_slice::<RuntimeManifest>(&bytes)
        && let Some(commit) = commit_from_manifest(&manifest)
    {
        return Some(commit);
    }
    read_server_state(root).map(|state| state.commit)
}

#[derive(Debug, Clone)]
struct UpstreamRevision {
    default_branch: String,
    commit: String,
}

fn validate_branch(branch: &str) -> Result<(), String> {
    if branch.is_empty()
        || branch.len() > 200
        || branch.contains(['\\', ':', '\0'])
        || branch.chars().any(char::is_control)
        || branch
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("GitHub returned an unsafe default branch name".to_owned());
    }
    Ok(())
}

fn github_status_message(status: StatusCode, remaining: Option<&str>, body: &str) -> String {
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && remaining.is_some_and(|value| value.trim() == "0"))
    {
        return format!(
            "GitHub API rate limit reached (HTTP {}); try again later",
            status.as_u16()
        );
    }
    let detail = serde_json::from_slice::<serde_json::Value>(body.as_bytes())
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(|item| item.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "no error detail".to_owned());
    format!("GitHub API answered HTTP {} ({detail})", status.as_u16())
}

async fn github_json(client: &Client, url: &Url) -> Result<serde_json::Value, String> {
    let mut response = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let remaining = response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body =
        crate::http_limits::read_response_text(&mut response, GITHUB_JSON_RESPONSE_LIMIT_BYTES)
            .await
            .map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(github_status_message(status, remaining.as_deref(), &body));
    }
    serde_json::from_str(&body)
        .map_err(|error| format!("GitHub API returned invalid JSON: {error}"))
}

async fn fetch_upstream() -> Result<UpstreamRevision, String> {
    let client = Client::builder()
        .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let repository = Url::parse(REPO_API).map_err(|error| error.to_string())?;
    let repo = github_json(&client, &repository).await?;
    let branch = repo
        .get("default_branch")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "GitHub repository response did not include default_branch".to_owned())?
        .to_owned();
    validate_branch(&branch)?;
    let mut commits = repository.clone();
    commits
        .path_segments_mut()
        .map_err(|_| "cannot build GitHub commits URL".to_owned())?
        .push("commits");
    for part in branch.split('/') {
        commits
            .path_segments_mut()
            .map_err(|_| "cannot build GitHub branch URL".to_owned())?
            .push(part);
    }
    let commit_value = github_json(&client, &commits).await?;
    let commit = commit_value
        .get("sha")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "GitHub commit response did not include sha".to_owned())?;
    Ok(UpstreamRevision {
        commit: normalize_commit(commit)?,
        default_branch: branch,
    })
}

fn archive_url(commit: &str) -> String {
    format!("https://github.com/spaceninjaserver/SpaceNinjaServer/archive/{commit}.zip")
}

fn skip_or_offline(
    root: &Path,
    installed: Option<String>,
    status: &'static str,
    message: String,
    latest: Option<String>,
) -> UpdateOutcome {
    append_update_log(root, &message);
    save_check(
        root,
        &ServerCheckRecord {
            checked_at: Utc::now().to_rfc3339(),
            status: status.to_owned(),
            message: message.clone(),
            latest_commit: latest.clone(),
        },
    );
    UpdateOutcome {
        component: "spaceNinjaServer",
        status,
        version: installed,
        updated: false,
        message: message.clone(),
        warnings: if status == "offline" || status == "failed" || status == "skipped" {
            vec![message]
        } else {
            Vec::new()
        },
    }
}

fn copy_regular_file(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("inspect {}: {error}", source.display()))?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(source, &metadata)
    {
        return Err(format!(
            "refusing non-regular preserve source {}",
            source.display()
        ));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let expected = metadata.len();
    let copied = fs::copy(source, destination)
        .map_err(|error| format!("preserve {}: {error}", source.display()))?;
    if copied != expected {
        return Err(format!("preserve size mismatch for {}", source.display()));
    }
    Ok(())
}

fn copy_tree_preserve(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
    if crate::file_ops::is_forbidden_link_reparse(source, &metadata) {
        return Err(format!("refusing reparse point {}", source.display()));
    }
    if metadata.file_type().is_file() {
        return copy_regular_file(source, destination);
    }
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "refusing non-regular preserve source {}",
            source.display()
        ));
    }
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    for entry in fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        copy_tree_preserve(&entry.path(), &destination.join(entry.file_name()))?;
    }
    Ok(())
}

/// Move a preserved tree without duplicating its data. Used at activation for
/// the large server-wide stripped-assets folder so the active tree gains it
/// while the quarantined rollback tree no longer retains a second copy.
fn move_tree_preserve(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("inspect preserved path {}: {error}", source.display()))?;
    if crate::file_ops::is_forbidden_link_reparse(source, &metadata) {
        return Err(format!("refusing reparse point {}", source.display()));
    }
    if metadata.file_type().is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        match fs::symlink_metadata(destination) {
            Ok(existing)
                if existing.file_type().is_file()
                    && !crate::file_ops::is_forbidden_link_reparse(destination, &existing) =>
            {
                fs::remove_file(destination).map_err(|error| error.to_string())?;
            }
            Ok(_) => {
                return Err(format!(
                    "refusing to replace non-regular preserved destination {}",
                    destination.display()
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        fs::rename(source, destination).map_err(|error| {
            format!(
                "move preserved file {} to {}: {error}",
                source.display(),
                destination.display()
            )
        })?;
        return Ok(());
    }
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "refusing non-regular preserve source {}",
            source.display()
        ));
    }
    match fs::symlink_metadata(destination) {
        Ok(existing)
            if existing.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(destination, &existing) => {}
        Ok(_) => {
            return Err(format!(
                "refusing to replace non-directory preserved destination {}",
                destination.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(destination).map_err(|error| error.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    for entry in fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        move_tree_preserve(&entry.path(), &destination.join(entry.file_name()))?;
    }
    fs::remove_dir(source).map_err(|error| error.to_string())
}

fn stripped_assets_path(server: &Path) -> std::path::PathBuf {
    server.join("static").join("data").join("stripped-assets")
}

pub(crate) fn move_stripped_assets(from_server: &Path, to_server: &Path) -> Result<(), String> {
    let source = stripped_assets_path(from_server);
    match fs::symlink_metadata(&source) {
        Ok(_) => move_tree_preserve(&source, &stripped_assets_path(to_server)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "inspect stripped assets {}: {error}",
            source.display()
        )),
    }
}

pub(crate) fn preserve_cert(old_server: &Path, staged_server: &Path) -> Result<(), String> {
    let cert = old_server.join("cert");
    let metadata = match fs::symlink_metadata(&cert) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "inspect preserved cert directory {}: {error}",
                cert.display()
            ));
        }
    };
    if crate::file_ops::is_forbidden_link_reparse(&cert, &metadata)
        || !metadata.file_type().is_dir()
    {
        return Err(format!(
            "refusing non-regular cert preserve source {}",
            cert.display()
        ));
    }
    copy_tree_preserve(&cert, &staged_server.join("cert"))
}

fn preserve_mongod_files(old_server: &Path, staged_server: &Path) -> Result<(), String> {
    let cache = old_server.join("node_modules").join(".cache");
    if cache.is_dir() {
        let target = staged_server.join("node_modules").join(".cache");
        for entry in fs::read_dir(&cache).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("mongod-") && name.ends_with(".exe") {
                copy_regular_file(&entry.path(), &target.join(entry.file_name()))?;
            }
        }
    }
    Ok(())
}

fn prepare_staged_server(
    extracted_server: &Path,
    old_server: &Path,
    staged_server: &Path,
) -> Result<(), String> {
    if staged_server.exists() {
        return Err("staged SpaceNinjaServer directory already exists".to_owned());
    }
    if let Some(parent) = staged_server.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::rename(extracted_server, staged_server)
        .map_err(|error| format!("move extracted SpaceNinjaServer into update staging: {error}"))?;
    write_local_server_config(staged_server).map_err(|error| error.message)?;
    // stripped-assets are moved during activation to avoid a second ~1 GB
    // copy in the rollback tree. mongod is copied once after `npm ci`, which
    // would otherwise immediately discard a pre-install copy.
    preserve_cert(old_server, staged_server)
}

fn sanity_check_server(server: &Path) -> Result<(), String> {
    for relative in [
        "src/index.ts",
        "package-lock.json",
        "package.json",
        "config.json",
    ] {
        if !server.join(relative).is_file() {
            return Err(format!("updated SpaceNinjaServer is missing {relative}"));
        }
    }
    let config: serde_json::Value = serde_json::from_slice(
        &fs::read(server.join("config.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("updated server config.json is invalid: {error}"))?;
    if !config.is_object() {
        return Err("updated server config.json is not an object".to_owned());
    }
    let modules = server.join("node_modules");
    if !modules.is_dir()
        || fs::read_dir(&modules)
            .map_err(|error| error.to_string())?
            .next()
            .is_none()
    {
        return Err("updated SpaceNinjaServer has no installed dependencies".to_owned());
    }
    Ok(())
}

fn updated_manifest(
    root: &Path,
    old_manifest: &RuntimeManifest,
    staged_server: &Path,
    commit: &str,
) -> Result<RuntimeManifest, String> {
    let mut manifest = old_manifest.clone();
    if manifest.schema_version != RUNTIME_MANIFEST_SCHEMA_VERSION {
        return Err("existing runtime manifest has an unsupported schema".to_owned());
    }
    let server_prefix = format!(
        "{}/",
        LauncherLayout::new(root)
            .server_dir()
            .strip_prefix(root)
            .map_err(|_| "SpaceNinjaServer directory is outside the launcher root".to_owned())?
            .to_string_lossy()
            .replace('\\', "/")
    );
    for component in &mut manifest.components {
        let relative = component.path.replace('\\', "/");
        let Some(inside_server) = relative.strip_prefix(&server_prefix) else {
            continue;
        };
        let path = staged_server.join(inside_server);
        component.sha256 = sha256_file(&path).map_err(|error| {
            format!("hash updated runtime component {}: {error}", component.name)
        })?;
        if component.name == "spaceNinjaServerEntry" {
            component.version = format!("{SERVER_ENTRY_VERSION_PREFIX}{commit}");
        }
    }
    if commit_from_manifest(&manifest).as_deref() != Some(commit) {
        return Err(
            "updated runtime manifest did not record the SpaceNinjaServer revision".to_owned(),
        );
    }
    Ok(manifest)
}

fn manifest_bytes(manifest: &RuntimeManifest) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Debug)]
struct QuarantinedServer {
    root: PathBuf,
    stamp: String,
    old_server: PathBuf,
    old_manifest: Option<PathBuf>,
    old_state: Option<PathBuf>,
}

impl QuarantinedServer {
    fn restore(&self) -> Result<(), String> {
        let layout = LauncherLayout::new(&self.root);
        let new_server = layout.server_dir();
        let mut failed = None;
        if new_server.exists() {
            let failed_server =
                new_server.with_file_name(format!("SpaceNinjaServer.failed-{}", self.stamp));
            if failed_server.exists() {
                return Err(format!(
                    "failed update already occupies {}",
                    failed_server.display()
                ));
            }
            if self.old_server.exists() {
                move_stripped_assets(&new_server, &self.old_server)
                    .map_err(|error| format!("return preserved stripped assets: {error}"))?;
            }
            fs::rename(&new_server, &failed_server)
                .map_err(|error| format!("quarantine failed server: {error}"))?;
            failed = Some(failed_server);
        }
        fs::rename(&self.old_server, new_server)
            .map_err(|error| format!("restore previous SpaceNinjaServer: {error}"))?;
        let manifest_path = layout.runtime_manifest_file();
        let state_path = layout.server_update_state_file();
        let _ = fs::remove_file(&manifest_path);
        let _ = fs::remove_file(&state_path);
        if let Some(backup) = &self.old_manifest {
            fs::rename(backup, &manifest_path)
                .map_err(|error| format!("restore previous runtime manifest: {error}"))?;
        }
        if let Some(backup) = &self.old_state {
            fs::rename(backup, &state_path)
                .map_err(|error| format!("restore previous server state: {error}"))?;
        }
        if let Some(failed_server) = failed {
            let _ = fs::remove_dir_all(failed_server);
        }
        Ok(())
    }

    fn remove(&self) -> Result<(), String> {
        if let Ok(metadata) = fs::symlink_metadata(&self.old_server) {
            if crate::file_ops::is_forbidden_link_reparse(&self.old_server, &metadata)
                || !metadata.is_dir()
            {
                return Err(format!(
                    "refusing to delete temporary server rollback that is not a regular directory: {}",
                    self.old_server.display()
                ));
            }
            fs::remove_dir_all(&self.old_server).map_err(|error| {
                format!(
                    "delete temporary server rollback {}: {error}",
                    self.old_server.display()
                )
            })?;
        }
        for backup in [&self.old_manifest, &self.old_state].into_iter().flatten() {
            match fs::symlink_metadata(backup) {
                Ok(metadata)
                    if metadata.file_type().is_file()
                        && !crate::file_ops::is_forbidden_link_reparse(backup, &metadata) =>
                {
                    fs::remove_file(backup).map_err(|error| {
                        format!(
                            "delete temporary server metadata backup {}: {error}",
                            backup.display()
                        )
                    })?;
                }
                Ok(_) => {
                    return Err(format!(
                        "refusing to delete temporary server metadata backup that is not a regular file: {}",
                        backup.display()
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "inspect temporary server metadata backup {}: {error}",
                        backup.display()
                    ));
                }
            }
        }
        Ok(())
    }
}

fn quarantine_server(root: &Path, stamp: &str) -> Result<QuarantinedServer, String> {
    let layout = LauncherLayout::new(root);
    let active_server = layout.server_dir();
    let old_server = active_server.with_file_name(format!("SpaceNinjaServer.old-{stamp}"));
    if fs::symlink_metadata(&old_server).is_ok() {
        return Err(format!(
            "temporary SpaceNinjaServer rollback path already exists: {}",
            old_server.display()
        ));
    }
    fs::rename(&active_server, &old_server)
        .map_err(|error| format!("quarantine previous SpaceNinjaServer for rollback: {error}"))?;
    let mut quarantined = QuarantinedServer {
        root: root.to_path_buf(),
        stamp: stamp.to_owned(),
        old_server,
        old_manifest: None,
        old_state: None,
    };
    let manifest = layout.runtime_manifest_file();
    if manifest.exists() {
        let destination = manifest.with_file_name(format!("manifest.json.old-{stamp}"));
        if let Err(error) = fs::rename(&manifest, &destination) {
            let _ = fs::rename(&quarantined.old_server, &active_server);
            return Err(format!("quarantine previous runtime manifest: {error}"));
        }
        quarantined.old_manifest = Some(destination);
    }
    let state = layout.server_update_state_file();
    if state.exists() {
        let destination = state.with_file_name(format!("server-update.json.old-{stamp}"));
        if let Err(error) = fs::rename(&state, &destination) {
            if let Some(backup) = &quarantined.old_manifest {
                let _ = fs::rename(backup, &manifest);
            }
            let _ = fs::rename(&quarantined.old_server, &active_server);
            return Err(format!("quarantine previous server state: {error}"));
        }
        quarantined.old_state = Some(destination);
    }
    Ok(quarantined)
}

/// Swap a verified staged server into `OpenWF-Core\SpaceNinjaServer`. The
/// previous tree is temporarily kept at `SpaceNinjaServer.old-<stamp>` and is restored
/// automatically if any activation step or final verification fails. On
/// success the temporary rollback copy and metadata backups are deleted.
fn activate_server_update(
    root: &Path,
    staged_server: &Path,
    new_manifest: &[u8],
    new_state: &[u8],
    stamp: &str,
    fail_after_swap: bool,
) -> Result<(), String> {
    let layout = LauncherLayout::new(root);
    invalidate_runtime_verification_cache();
    let quarantined = quarantine_server(root, stamp)?;
    let activation = (|| -> Result<(), String> {
        let active_server = layout.server_dir();
        fs::rename(staged_server, &active_server)
            .map_err(|error| format!("activate updated SpaceNinjaServer: {error}"))?;
        move_stripped_assets(&quarantined.old_server, &active_server)
            .map_err(|error| format!("preserve stripped assets: {error}"))?;
        atomic_write(&layout.runtime_manifest_file(), new_manifest)
            .map_err(|error| format!("activate updated runtime manifest: {error}"))?;
        atomic_write(&layout.server_update_state_file(), new_state)
            .map_err(|error| format!("write updated server state: {error}"))?;
        verify_runtime(root).map_err(|error| format!("verify activated runtime: {error}"))?;
        if fail_after_swap {
            return Err("simulated activation verification failure".to_owned());
        }
        Ok(())
    })();
    if let Err(error) = activation {
        let rollback = quarantined.restore();
        invalidate_runtime_verification_cache();
        if let Err(restore_error) = rollback {
            return Err(format!(
                "{error}; automatic rollback also failed: {restore_error}. Previous server remains at {}",
                quarantined.old_server.display()
            ));
        }
        return Err(format!(
            "{error}; the previous SpaceNinjaServer was restored automatically"
        ));
    }
    invalidate_runtime_verification_cache();
    if let Err(error) = quarantined.remove() {
        crate::launcher_log::record_process(
            "WARN",
            "server.rollback_cleanup_failed",
            &[("error", error.as_str())],
        );
    }
    Ok(())
}

fn cleanup_update_stage(root: &Path, stage_root: &Path) {
    let _ = fs::remove_dir_all(stage_root);
    let _ = LauncherLayout::new(root).cleanup_empty_work();
}

fn cleanup_downloaded_update_archive(_root: &Path, archive: &Path) {
    let metadata = match fs::symlink_metadata(archive) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "server.update_archive_cleanup_failed",
                &[
                    ("path", archive.to_string_lossy().as_ref()),
                    ("error", detail.as_str()),
                ],
            );
            return;
        }
    };
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(archive, &metadata)
    {
        crate::launcher_log::record_process(
            "WARN",
            "server.update_archive_cleanup_skipped",
            &[("path", archive.to_string_lossy().as_ref())],
        );
        return;
    }
    if let Err(error) = fs::remove_file(archive) {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "server.update_archive_cleanup_failed",
            &[
                ("path", archive.to_string_lossy().as_ref()),
                ("error", detail.as_str()),
            ],
        );
    }
}

pub async fn update_space_ninja_server(root: &Path) -> UpdateOutcome {
    let layout = LauncherLayout::new(root);
    let old_manifest = match verify_runtime(root) {
        Ok(manifest) => manifest,
        Err(error) => {
            return skip_or_offline(
                root,
                installed_commit(root),
                "skipped",
                format!(
                    "SpaceNinjaServer was not updated because the installed runtime is not verified: {error}"
                ),
                None,
            );
        }
    };
    let installed = commit_from_manifest(&old_manifest).or_else(|| installed_commit(root));
    let upstream = match tokio::time::timeout(Duration::from_secs(12), fetch_upstream()).await {
        Ok(Ok(upstream)) => upstream,
        Ok(Err(error)) => {
            let message = format!(
                "SpaceNinjaServer update check was unavailable: {error}. Existing local runtime will be used."
            );
            return skip_or_offline(root, installed, "offline", message, None);
        }
        Err(_) => {
            let message = "SpaceNinjaServer update check timed out after 12 seconds. Existing local runtime will be used.".to_owned();
            return skip_or_offline(root, installed, "offline", message, None);
        }
    };
    if installed.as_deref() == Some(upstream.commit.as_str()) {
        let message = format!(
            "SpaceNinjaServer {} is already the latest {} commit.",
            &upstream.commit[..12],
            upstream.default_branch
        );
        return skip_or_offline(root, installed, "upToDate", message, Some(upstream.commit));
    }
    let message = format!(
        "Updating SpaceNinjaServer {} -> {} on {}",
        installed
            .as_deref()
            .map(|value| &value[..12])
            .unwrap_or("unknown"),
        &upstream.commit[..12],
        upstream.default_branch
    );
    append_update_log(root, &message);
    let stamp = format!("{}-{}", Utc::now().timestamp_millis(), std::process::id());
    let stage_root = layout.work_updater_dir().join(format!("server-{stamp}"));
    let staged_server = stage_root.join("SpaceNinjaServer");
    let log_path = layout.bootstrap_log_file();
    let archive = layout
        .runtime_download_cache_dir()
        .join(format!("SpaceNinjaServer-{}.zip", upstream.commit));
    let url = archive_url(&upstream.commit);
    let summary = match download(
        &DownloadRequest {
            url: url.clone(),
            destination: archive.clone(),
            expected_size: None,
            expected_sha256: None,
        },
        None,
        |_| {},
    )
    .await
    {
        Ok(summary) => summary,
        Err(error) => {
            cleanup_downloaded_update_archive(root, &archive);
            return skip_or_offline(
                root,
                installed,
                "offline",
                format!(
                    "SpaceNinjaServer {} archive could not be downloaded: {error}. Existing local runtime will be used.",
                    &upstream.commit[..12]
                ),
                Some(upstream.commit),
            );
        }
    };
    let cancel = CancelFlag::new();
    let work: Result<(), String> = async {
        let extraction = stage_root.join("extract");
        fs::create_dir_all(&extraction).map_err(|error| error.to_string())?;
        extract_archive_with_tar(
            &archive,
            &extraction,
            &cancel,
            &format!("extracting SpaceNinjaServer {}", upstream.commit),
            &log_path,
        )
        .await
        .map_err(|error| error.message)?;
        let extracted = single_extracted_directory(&extraction, "SpaceNinjaServer")
            .map_err(|error| error.message)?;
        prepare_staged_server(&extracted, &layout.server_dir(), &staged_server)?;
        let node = layout.node_exe();
        let npm = layout.npm_cli();
        if !node.is_file() || !npm.is_file() {
            return Err("portable Node/npm is missing from the verified runtime".to_owned());
        }
        run_npm_ci(
            root,
            &node,
            &npm,
            &staged_server,
            &cancel,
            "installing updated SpaceNinjaServer dependencies",
            &log_path,
        )
        .await
        .map_err(|error| error.message)?;
        // `npm ci` replaces node_modules. Re-copy the cached MongoDB binary
        // from the still-active old server after dependency installation.
        preserve_mongod_files(&layout.server_dir(), &staged_server)?;
        sanity_check_server(&staged_server)?;
        Ok(())
    }
    .await;
    if let Err(error) = work {
        append_update_log(root, &format!("SpaceNinjaServer staging failed: {error}"));
        cleanup_update_stage(root, &stage_root);
        cleanup_downloaded_update_archive(root, &archive);
        return skip_or_offline(
            root,
            installed,
            "failed",
            format!(
                "SpaceNinjaServer update was not activated: {error}. Existing local runtime will be used."
            ),
            Some(upstream.commit),
        );
    }
    let manifest = match updated_manifest(root, &old_manifest, &staged_server, &upstream.commit) {
        Ok(manifest) => manifest,
        Err(error) => {
            append_update_log(
                root,
                &format!("SpaceNinjaServer manifest preparation failed: {error}"),
            );
            cleanup_update_stage(root, &stage_root);
            cleanup_downloaded_update_archive(root, &archive);
            return skip_or_offline(
                root,
                installed,
                "failed",
                format!(
                    "SpaceNinjaServer update was not activated: {error}. Existing local runtime will be used."
                ),
                Some(upstream.commit),
            );
        }
    };
    let new_manifest = match manifest_bytes(&manifest) {
        Ok(bytes) => bytes,
        Err(error) => {
            cleanup_update_stage(root, &stage_root);
            cleanup_downloaded_update_archive(root, &archive);
            return skip_or_offline(
                root,
                installed,
                "failed",
                format!(
                    "SpaceNinjaServer update was not activated: {error}. Existing local runtime will be used."
                ),
                Some(upstream.commit),
            );
        }
    };
    let state = ServerState {
        schema_version: STATE_SCHEMA,
        commit: upstream.commit.clone(),
        previous_commit: installed.clone(),
        archive_sha256: summary.sha256.clone(),
        installed_at: Utc::now().to_rfc3339(),
    };
    let new_state = match serde_json::to_vec_pretty(&state) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            bytes
        }
        Err(error) => {
            cleanup_update_stage(root, &stage_root);
            cleanup_downloaded_update_archive(root, &archive);
            return skip_or_offline(
                root,
                installed,
                "failed",
                format!(
                    "SpaceNinjaServer update was not activated: {error}. Existing local runtime will be used."
                ),
                Some(upstream.commit),
            );
        }
    };
    match activate_server_update(
        root,
        &staged_server,
        &new_manifest,
        &new_state,
        &stamp,
        false,
    ) {
        Ok(()) => {
            cleanup_update_stage(root, &stage_root);
            cleanup_downloaded_update_archive(root, &archive);
            let message = format!(
                "SpaceNinjaServer updated to {} on {}",
                &upstream.commit[..12],
                upstream.default_branch
            );
            append_update_log(root, &message);
            save_check(
                root,
                &ServerCheckRecord {
                    checked_at: Utc::now().to_rfc3339(),
                    status: "updated".to_owned(),
                    message: message.clone(),
                    latest_commit: Some(upstream.commit.clone()),
                },
            );
            UpdateOutcome {
                component: "spaceNinjaServer",
                status: "updated",
                version: Some(upstream.commit),
                updated: true,
                message,
                warnings: Vec::new(),
            }
        }
        Err(error) => {
            cleanup_update_stage(root, &stage_root);
            cleanup_downloaded_update_archive(root, &archive);
            append_update_log(root, &error);
            skip_or_offline(
                root,
                installed,
                "failed",
                format!("{error}. Existing local runtime will be used."),
                Some(upstream.commit),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ServerState, activate_server_update, cleanup_downloaded_update_archive, manifest_bytes,
        prepare_staged_server, preserve_mongod_files, updated_manifest,
    };
    use crate::layout::LauncherLayout;
    use crate::runtime_manifest::verify_runtime;
    use crate::runtime_provision::{load_bootstrap_config, write_runtime_manifest};
    use reqwest::StatusCode;
    use tempfile::tempdir;

    fn write_runtime(root: &std::path::Path) {
        let config = load_bootstrap_config().unwrap();
        let layout = crate::layout::LauncherLayout::new(root);
        for (relative, bytes) in [
            ("Launcher/runtime/node/node.exe", b"node".as_slice()),
            (
                "OpenWF-Core/SpaceNinjaServer/src/index.ts",
                b"old entry".as_slice(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/package-lock.json",
                b"old lock".as_slice(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/package.json",
                b"{\"name\":\"sns\"}".as_slice(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/config.json",
                b"{\"bindAddress\":\"127.0.0.1\"}".as_slice(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/config-vanilla.json",
                b"{\"bindAddress\":\"0.0.0.0\",\"logger\":{}}".as_slice(),
            ),
            (
                "OpenWF-Core/SpaceNinjaServer/node_modules/.cache/mongod-x64-win32-7.0.34.exe",
                b"mongo exe".as_slice(),
            ),
            (
                "Launcher/runtime/acquisition/worker/src/run-mango.js",
                b"worker".as_slice(),
            ),
            (
                "Launcher/runtime/acquisition/worker/node_modules/steam-manifest-tools/package.json",
                b"{\"version\":\"0.1.14\"}".as_slice(),
            ),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let _ = layout;
        write_runtime_manifest(root, &config).unwrap();
    }

    fn extracted_new_server(parent: &std::path::Path) -> std::path::PathBuf {
        let source = parent.join("SpaceNinjaServer-new");
        std::fs::create_dir_all(source.join("src")).unwrap();
        std::fs::create_dir_all(source.join("node_modules/dependency")).unwrap();
        std::fs::write(source.join("src/index.ts"), b"new entry").unwrap();
        std::fs::write(source.join("package-lock.json"), b"new lock").unwrap();
        std::fs::write(source.join("package.json"), b"{\"name\":\"sns\"}").unwrap();
        std::fs::write(
            source.join("config-vanilla.json"),
            b"{\"bindAddress\":\"0.0.0.0\",\"logger\":{},\"skipTutorial\":false}",
        )
        .unwrap();
        std::fs::write(source.join("node_modules/dependency/index.js"), b"x").unwrap();
        source
    }

    #[test]
    fn staging_preserves_certs_defers_assets_and_copies_mongod_only_after_npm_ci() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = LauncherLayout::new(root);
        write_runtime(root);
        let old_server = layout.server_dir();
        std::fs::create_dir_all(old_server.join("static/data/stripped-assets/0")).unwrap();
        std::fs::create_dir_all(old_server.join("cert")).unwrap();
        std::fs::write(
            old_server.join("static/data/stripped-assets/0/blob.bin"),
            b"assets",
        )
        .unwrap();
        std::fs::write(old_server.join("cert/cert.pem"), b"cert").unwrap();
        std::fs::write(old_server.join("cert/key.pem"), b"key").unwrap();
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let extracted = extracted_new_server(&layout.work_updater_dir());
        let staged = layout.work_updater_dir().join("staged-server");
        prepare_staged_server(&extracted, &old_server, &staged).unwrap();
        assert!(
            !staged.join("static/data/stripped-assets").exists(),
            "large assets are moved during activation, not copied into staging"
        );
        assert_eq!(
            std::fs::read(old_server.join("static/data/stripped-assets/0/blob.bin")).unwrap(),
            b"assets",
            "the still-active server keeps its assets until activation"
        );
        assert_eq!(std::fs::read(staged.join("cert/key.pem")).unwrap(), b"key");
        assert!(
            !staged
                .join("node_modules/.cache/mongod-x64-win32-7.0.34.exe")
                .exists(),
            "mongod must not be copied before npm ci wipes node_modules"
        );
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            assert_eq!(std::fs::read(root.join(relative)).unwrap(), bytes);
        }
        // `npm ci` recreates node_modules. The single post-install preservation
        // step puts cached mongod back without touching cert or stripped assets.
        std::fs::remove_dir_all(staged.join("node_modules")).unwrap();
        std::fs::create_dir_all(staged.join("node_modules/dependency")).unwrap();
        preserve_mongod_files(&old_server, &staged).unwrap();
        assert_eq!(
            std::fs::read(staged.join("node_modules/.cache/mongod-x64-win32-7.0.34.exe")).unwrap(),
            b"mongo exe"
        );
    }

    #[test]
    fn activation_failure_restores_previous_server_manifest_and_state() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = LauncherLayout::new(root);
        write_runtime(root);
        let old_server = layout.server_dir();
        std::fs::create_dir_all(old_server.join("node_modules/.cache")).unwrap();
        std::fs::write(
            old_server.join("node_modules/.cache/mongod-x64-win32-7.0.34.exe"),
            b"mongo exe",
        )
        .unwrap();
        std::fs::create_dir_all(old_server.join("static/data/stripped-assets/0")).unwrap();
        std::fs::write(
            old_server.join("static/data/stripped-assets/0/blob.bin"),
            b"rollback assets",
        )
        .unwrap();
        let old_manifest_bytes = std::fs::read(layout.runtime_manifest_file()).unwrap();
        let old_manifest = verify_runtime(root).unwrap();
        let old_state_bytes = b"{\"sentinel\":\"old state\"}";
        std::fs::create_dir_all(layout.state_dir()).unwrap();
        std::fs::write(layout.server_update_state_file(), old_state_bytes).unwrap();
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let extracted = extracted_new_server(&layout.work_updater_dir());
        let staged = layout.work_updater_dir().join("staged-server");
        prepare_staged_server(&extracted, &old_server, &staged).unwrap();
        preserve_mongod_files(&old_server, &staged).unwrap();
        let commit = "b".repeat(40);
        let manifest = updated_manifest(root, &old_manifest, &staged, &commit).unwrap();
        let manifest = manifest_bytes(&manifest).unwrap();
        let state = ServerState {
            schema_version: 1,
            commit: commit.clone(),
            previous_commit: None,
            archive_sha256: "a".repeat(64),
            installed_at: "now".to_owned(),
        };
        let state_bytes = serde_json::to_vec(&state).unwrap();
        let error = activate_server_update(
            root,
            &staged,
            &manifest,
            &state_bytes,
            "rollback-test",
            true,
        )
        .expect_err("injected activation failure");
        assert!(error.contains("restored automatically"));
        verify_runtime(root).expect("old runtime is valid after rollback");
        assert_eq!(
            std::fs::read(layout.runtime_manifest_file()).unwrap(),
            old_manifest_bytes
        );
        assert_eq!(
            std::fs::read(layout.server_update_state_file()).unwrap(),
            old_state_bytes
        );
        assert_eq!(
            std::fs::read(layout.server_dir().join("src/index.ts")).unwrap(),
            b"old entry"
        );
        assert!(!root.join("trash").exists());
        assert_eq!(
            std::fs::read(
                layout
                    .server_dir()
                    .join("static/data/stripped-assets/0/blob.bin")
            )
            .unwrap(),
            b"rollback assets",
            "rollback returns the moved assets to the restored server"
        );
        assert!(
            std::fs::read_dir(layout.core_dir())
                .unwrap()
                .flatten()
                .all(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    !name.contains(".old-") && !name.contains(".failed-")
                }),
            "the failed update must clean temporary rollback and failed trees"
        );
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            assert_eq!(std::fs::read(root.join(relative)).unwrap(), bytes);
        }
    }

    #[test]
    fn successful_activation_seals_new_manifest_deletes_old_server_and_leaves_protected_roots_alone()
     {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let layout = LauncherLayout::new(root);
        write_runtime(root);
        let old_server = layout.server_dir();
        std::fs::create_dir_all(old_server.join("node_modules/.cache")).unwrap();
        std::fs::write(
            old_server.join("node_modules/.cache/mongod-x64-win32-7.0.34.exe"),
            b"mongo exe",
        )
        .unwrap();
        std::fs::create_dir_all(old_server.join("static/data/stripped-assets/0")).unwrap();
        std::fs::write(
            old_server.join("static/data/stripped-assets/0/blob.bin"),
            b"success assets",
        )
        .unwrap();
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let old_manifest = verify_runtime(root).unwrap();
        let extracted = extracted_new_server(&layout.work_updater_dir());
        let staged = layout.work_updater_dir().join("staged-server");
        prepare_staged_server(&extracted, &old_server, &staged).unwrap();
        preserve_mongod_files(&old_server, &staged).unwrap();
        let commit = "c".repeat(40);
        let manifest = updated_manifest(root, &old_manifest, &staged, &commit).unwrap();
        let manifest = manifest_bytes(&manifest).unwrap();
        let state = ServerState {
            schema_version: 1,
            commit: commit.clone(),
            previous_commit: None,
            archive_sha256: "d".repeat(64),
            installed_at: "now".to_owned(),
        };
        let state_bytes = serde_json::to_vec(&state).unwrap();
        activate_server_update(
            root,
            &staged,
            &manifest,
            &state_bytes,
            "success-test",
            false,
        )
        .unwrap();
        let active = verify_runtime(root).unwrap();
        assert_eq!(super::commit_from_manifest(&active), Some(commit));
        assert_eq!(
            std::fs::read(layout.server_dir().join("src/index.ts")).unwrap(),
            b"new entry"
        );
        assert!(!root.join("trash").exists());
        assert_eq!(
            std::fs::read(
                layout
                    .server_dir()
                    .join("static/data/stripped-assets/0/blob.bin")
            )
            .unwrap(),
            b"success assets",
            "the active updated server keeps the preserved asset tree"
        );
        assert!(
            std::fs::read_dir(layout.core_dir())
                .unwrap()
                .flatten()
                .all(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    !name.contains(".old-") && !name.contains(".failed-")
                }),
            "the temporary rollback copy must be deleted after successful activation"
        );
        for (relative, bytes) in [
            (
                "OpenWF-Core/ServerData/config.json",
                b"server config".as_slice(),
            ),
            ("Games/demo/marker", b"instance".as_slice()),
            (
                "OpenWF-Core/ServerData/backups/demo/marker",
                b"backup".as_slice(),
            ),
            ("Launcher/cache/bases/230411-1/marker", b"base".as_slice()),
        ] {
            assert_eq!(std::fs::read(root.join(relative)).unwrap(), bytes);
        }
    }

    #[test]
    fn github_rate_limits_have_a_specific_non_retrying_message() {
        assert!(
            super::github_status_message(StatusCode::TOO_MANY_REQUESTS, Some("0"), "")
                .contains("rate limit")
        );
        assert!(
            super::github_status_message(StatusCode::FORBIDDEN, Some("0"), "")
                .contains("rate limit")
        );
        assert!(
            super::github_status_message(
                StatusCode::FORBIDDEN,
                Some("50"),
                "{\"message\":\"Resource not accessible\"}"
            )
            .contains("Resource not accessible")
        );
        assert!(super::normalize_commit("FD2097845520C2117B169FA3713A29E8CB63A3D3").is_ok());
        assert!(super::normalize_commit("../bad").is_err());
    }

    #[test]
    fn completed_server_download_archive_is_removed_without_following_reparse_targets() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let downloads = LauncherLayout::new(root).runtime_download_cache_dir();
        std::fs::create_dir_all(&downloads).unwrap();
        let archive = downloads.join("SpaceNinjaServer-deadbeef.zip");
        std::fs::write(&archive, b"downloaded source archive").unwrap();
        cleanup_downloaded_update_archive(root, &archive);
        assert!(!archive.exists());
        cleanup_downloaded_update_archive(root, &archive);

        let unexpected_directory = downloads.join("SpaceNinjaServer-directory.zip");
        std::fs::create_dir_all(&unexpected_directory).unwrap();
        std::fs::write(unexpected_directory.join("keep.txt"), b"keep").unwrap();
        cleanup_downloaded_update_archive(root, &unexpected_directory);
        assert!(unexpected_directory.join("keep.txt").is_file());
    }
}
