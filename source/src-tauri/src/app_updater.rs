//! Signed GitHub Releases checks and the guarded, self-replacing launcher updater.
//!
//! GitHub supplies bytes and availability only. Trust comes from an offline
//! Ed25519 signature over the exact manifest bytes and from rechecking the
//! asset size and SHA-256 before download completion, before apply, and again
//! inside the tiny helper before it touches the live executable.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use openwf_core::updates::{
    ReleaseAssessment, ReleaseManifest, ReleaseVersion, SignedReleaseEnvelope, TrustedUpdateKeys,
    UpdateVerificationError, evaluate_signed_release, verify_signed_release,
};
use rand_core::{OsRng, RngCore};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tokio::sync::watch;

use crate::CREATE_NO_WINDOW;
use crate::download::{DownloadRequest, download};
use crate::file_ops::atomic_write;
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::log_rotation::append_line;
use crate::runtime_provision::sha256_file;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager, ensure_configured};

pub const DEFAULT_MANIFEST_URL: &str = "https://github.com/andomort/OpenWF-Launcher/releases/latest/download/openwf-launcher-release.json";
pub const MANIFEST_URL_ENV: &str = "OPENWF_UPDATE_MANIFEST_URL";
pub const TRUSTED_UPDATE_KEYS_JSON: &str = include_str!("../resources/update-keys.json");
pub const UPDATE_JOB_KIND: &str = "launcherUpdate";
pub const APPLY_UPDATE_ARG: &str = "--openwf-apply-update";
pub const UPDATE_HANDSHAKE_ARG: &str = "--openwf-update-handshake";
pub const HANDSHAKE_TOKEN_ENV: &str = "OPENWF_UPDATE_HANDSHAKE_TOKEN";
pub const STAGED_ENVELOPE_FILE: &str = "openwf-launcher-release.json";
pub const ROLLBACK_NOTICE_SCHEMA_VERSION: u32 = 1;
pub const ROLLBACK_NOTICE_FILE: &str = "last-update-rollback.json";

const APPLY_JOURNAL_SCHEMA_VERSION: u32 = 1;
const MAX_MANIFEST_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_BYTES: u64 = 64 * 1024;
const UPDATE_STAGING_HEADROOM_BYTES: u64 = 256 * 1024 * 1024;
const CHECK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const PARENT_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Covers transient anti-malware and kernel release delays without turning a
/// genuinely stuck file handle into an unbounded helper hang.
const RENAME_RETRY_DELAYS_MS: [u64; 6] = [50, 100, 200, 400, 800, 1200];
const HELPER_EXIT_MALFORMED_JOURNAL: i32 = 2;
const HELPER_EXIT_PARENT_TIMEOUT: i32 = 3;
const HELPER_EXIT_SWAP_FAILED: i32 = 4;
const HELPER_EXIT_RESTORE_FAILED: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LauncherUpdateState {
    UpToDate,
    UpdateAvailable,
    Offline,
    UnconfiguredKeys,
    VerificationFailed,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherUpdateOffer {
    pub version: String,
    pub published_at: String,
    pub release_notes: String,
    pub asset_name: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RollbackNotice {
    pub schema_version: u32,
    pub failed_version: String,
    pub reason: String,
    pub message: String,
    pub occurred_at: String,
    pub target_executable: String,
    pub log_path: String,
    pub notice_path: String,
    pub journal_path: String,
    pub restored_previous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherUpdateStatus {
    pub current_version: String,
    pub channel: &'static str,
    pub state: LauncherUpdateState,
    pub offer: Option<LauncherUpdateOffer>,
    pub message: String,
    pub last_rollback_notice: Option<RollbackNotice>,
    /// True only after the exact staged envelope and executable verify again.
    pub staged_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StagedLauncherUpdate {
    pub version: String,
    pub executable_name: String,
    pub executable_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub manifest_path: String,
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyUpdateReceipt {
    pub version: String,
    pub journal_path: String,
    pub helper_pid: u32,
}

#[derive(Debug, Clone)]
struct PendingOffer {
    envelope: SignedReleaseEnvelope,
    manifest: ReleaseManifest,
    keys: TrustedUpdateKeys,
}

/// Shared per-process update check deduplication and last verified offer.
///
/// The verified offer exists only in memory. A restarted process must check
/// again before it may download or apply anything.
#[derive(Default)]
pub struct LauncherUpdater {
    check_state: StdMutex<Option<watch::Receiver<Option<LauncherUpdateStatus>>>>,
    pending: StdMutex<Option<PendingOffer>>,
    apply_in_progress: AtomicBool,
}

impl LauncherUpdater {
    pub fn new() -> Self {
        Self::default()
    }

    fn pending_offer(&self) -> Option<PendingOffer> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn apply_pending_change(&self, change: PendingChange) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match change {
            PendingChange::Keep => {}
            PendingChange::Clear => *pending = None,
            PendingChange::Set(offer) => *pending = Some(*offer),
        }
    }

    fn begin_apply(&self) -> Option<ApplyInProgressGuard<'_>> {
        if self.apply_in_progress.swap(true, Ordering::SeqCst) {
            return None;
        }
        Some(ApplyInProgressGuard {
            flag: &self.apply_in_progress,
            released: false,
        })
    }

    /// Run one network check, or join the already in-flight check.
    ///
    /// Followers receive the leader's exact structured status and never issue
    /// a duplicate HTTP request. If a leader is cancelled or panics, its slot
    /// is cleared and a waiting caller retries instead of hanging.
    pub async fn check(
        &self,
        root: &Path,
        manifest_url: &str,
        current_version: &str,
        keys: &TrustedUpdateKeys,
    ) -> LauncherUpdateStatus {
        loop {
            enum Role {
                Leader(watch::Sender<Option<LauncherUpdateStatus>>),
                Follower(watch::Receiver<Option<LauncherUpdateStatus>>),
            }
            let role = {
                let mut slot = self
                    .check_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(receiver) = slot.as_ref() {
                    Role::Follower(receiver.clone())
                } else {
                    let (sender, receiver) = watch::channel(None);
                    *slot = Some(receiver);
                    Role::Leader(sender)
                }
            };
            match role {
                Role::Follower(mut receiver) => loop {
                    if let Some(status) = receiver.borrow().clone() {
                        return status;
                    }
                    if receiver.changed().await.is_err() {
                        break;
                    }
                },
                Role::Leader(sender) => {
                    let mut reset = InflightReset {
                        updater: self,
                        active: true,
                    };
                    let (status, pending_change) = self
                        .check_impl(root, manifest_url, current_version, keys)
                        .await;
                    self.apply_pending_change(pending_change);
                    let _ = sender.send(Some(status.clone()));
                    reset.clear();
                    return status;
                }
            }
        }
    }

    async fn check_impl(
        &self,
        root: &Path,
        manifest_url: &str,
        current_version: &str,
        keys: &TrustedUpdateKeys,
    ) -> (LauncherUpdateStatus, PendingChange) {
        let notice = read_last_rollback_notice(root);
        let status = |state, offer, message, staged_ready| LauncherUpdateStatus {
            current_version: current_version.to_owned(),
            channel: openwf_core::updates::CHANNEL_STABLE,
            state,
            offer,
            message,
            last_rollback_notice: notice.clone(),
            staged_ready,
        };
        if keys.keys.is_empty() {
            return (
                status(
                    LauncherUpdateState::UnconfiguredKeys,
                    None,
                    "Launcher update signing keys are not configured in this build (no_signing_keys_configured). No update can be verified, downloaded, or installed.".to_owned(),
                    false,
                ),
                PendingChange::Clear,
            );
        }
        if let Err(error) = validate_manifest_channel_url(manifest_url) {
            return (
                status(LauncherUpdateState::Error, None, error, false),
                PendingChange::Keep,
            );
        }
        let client = match Client::builder()
            .user_agent(format!("OpenWF-Launcher/{current_version}"))
            .connect_timeout(CHECK_CONNECT_TIMEOUT)
            .timeout(CHECK_TOTAL_TIMEOUT)
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                return (
                    status(
                        LauncherUpdateState::Error,
                        None,
                        format!(
                            "The launcher update HTTP client could not be initialized: {error}"
                        ),
                        false,
                    ),
                    PendingChange::Keep,
                );
            }
        };
        let body = match fetch_manifest_envelope(&client, manifest_url).await {
            FetchOutcome::Body(body) => body,
            FetchOutcome::Offline(message) => {
                return (
                    status(LauncherUpdateState::Offline, None, message, false),
                    PendingChange::Keep,
                );
            }
            FetchOutcome::Error(message) => {
                return (
                    status(LauncherUpdateState::Error, None, message, false),
                    PendingChange::Keep,
                );
            }
        };
        let envelope: SignedReleaseEnvelope = match serde_json::from_str(&body) {
            Ok(envelope) => envelope,
            Err(error) => {
                return (
                    status(
                        LauncherUpdateState::VerificationFailed,
                        None,
                        format!("The downloaded release envelope is malformed: {error}"),
                        false,
                    ),
                    PendingChange::Clear,
                );
            }
        };
        match evaluate_signed_release(&envelope, keys, current_version) {
            Ok(ReleaseAssessment::UpToDate(manifest)) => (
                status(
                    LauncherUpdateState::UpToDate,
                    None,
                    format!(
                        "OpenWF-Launcher v{} is up to date on the Stable channel.",
                        manifest.version
                    ),
                    false,
                ),
                PendingChange::Clear,
            ),
            Ok(ReleaseAssessment::UpdateAvailable(release)) => {
                let pending = PendingOffer {
                    envelope,
                    manifest: release.manifest.clone(),
                    keys: keys.clone(),
                };
                let staged_ready = verify_staged_payload(root, &pending, current_version).is_ok();
                let offer = LauncherUpdateOffer {
                    version: release.manifest.version.clone(),
                    published_at: release.manifest.published_at.clone(),
                    release_notes: release.manifest.release_notes.clone(),
                    asset_name: release.manifest.asset.file_name.clone(),
                    size_bytes: release.manifest.asset.size_bytes,
                };
                let message = if staged_ready {
                    format!(
                        "OpenWF-Launcher v{} is verified and ready to install. Restarting will close the launcher only.",
                        offer.version
                    )
                } else {
                    format!(
                        "OpenWF-Launcher v{} is available. Download it when you choose; updating never starts automatically.",
                        offer.version
                    )
                };
                (
                    status(
                        LauncherUpdateState::UpdateAvailable,
                        Some(offer),
                        message,
                        staged_ready,
                    ),
                    PendingChange::Set(Box::new(pending)),
                )
            }
            Err(error) if error.code == "no_signing_keys_configured" => (
                status(
                    LauncherUpdateState::UnconfiguredKeys,
                    None,
                    format!("{} No update was accepted.", error.message),
                    false,
                ),
                PendingChange::Clear,
            ),
            Err(error) if error.code == "current_version_invalid" => (
                status(LauncherUpdateState::Error, None, error.message, false),
                PendingChange::Keep,
            ),
            Err(error) => (
                status(
                    LauncherUpdateState::VerificationFailed,
                    None,
                    format!(
                        "Launcher update verification failed ({}): {}",
                        error.code, error.message
                    ),
                    false,
                ),
                PendingChange::Clear,
            ),
        }
    }
}

enum PendingChange {
    Keep,
    Clear,
    Set(Box<PendingOffer>),
}

struct ApplyInProgressGuard<'a> {
    flag: &'a AtomicBool,
    released: bool,
}

impl ApplyInProgressGuard<'_> {
    fn keep_until_process_exit(&mut self) {
        self.released = true;
    }
}

impl Drop for ApplyInProgressGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.flag.store(false, Ordering::SeqCst);
        }
    }
}

struct InflightReset<'a> {
    updater: &'a LauncherUpdater,
    active: bool,
}

impl InflightReset<'_> {
    fn clear(&mut self) {
        if self.active {
            *self
                .updater
                .check_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            self.active = false;
        }
    }
}

impl Drop for InflightReset<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

fn validate_manifest_channel_url(value: &str) -> Result<(), String> {
    let url =
        Url::parse(value).map_err(|error| format!("Update manifest URL is invalid: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Update manifest URL must not contain credentials.".to_owned());
    }
    if url.fragment().is_some() {
        return Err("Update manifest URL must not contain a fragment.".to_owned());
    }
    let loopback_trial =
        cfg!(debug_assertions) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if loopback_trial {
        return Ok(());
    }
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(format!(
            "{MANIFEST_URL_ENV} must be an absolute HTTPS URL (HTTP is allowed only for literal 127.0.0.1 in tests/debug builds)."
        ));
    }
    Ok(())
}

enum FetchOutcome {
    Body(String),
    Offline(String),
    Error(String),
}

async fn fetch_manifest_envelope(client: &Client, url: &str) -> FetchOutcome {
    let response = match client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return FetchOutcome::Offline(format!(
                "Could not reach GitHub Releases for a launcher update check: {error}. Installed versions remain playable."
            ));
        }
    };
    // Reject an unexpected downgrade redirect even in debug builds unless the
    // final endpoint is the explicit debug loopback exception.
    let final_url = response.url().as_str();
    if validate_manifest_channel_url(final_url).is_err() {
        return FetchOutcome::Error(
            "The update check was redirected to an address that is not allowed.".to_owned(),
        );
    }
    let status = response.status();
    if !status.is_success() {
        let message = match status {
            StatusCode::TOO_MANY_REQUESTS => {
                "GitHub is rate-limiting launcher update checks (HTTP 429). Try again later; installed versions remain playable.".to_owned()
            }
            StatusCode::FORBIDDEN => {
                "GitHub refused the launcher update check (HTTP 403), possibly because of a rate limit or private release. Try again later; installed versions remain playable.".to_owned()
            }
            StatusCode::NOT_FOUND => {
                "No signed launcher release manifest is published at the Stable channel yet (HTTP 404).".to_owned()
            }
            _ if status.is_server_error() => format!(
                "GitHub Releases is temporarily unavailable for launcher updates (HTTP {}). Try again later; installed versions remain playable.",
                status.as_u16()
            ),
            _ => format!(
                "The launcher update check was answered with HTTP {}.",
                status.as_u16()
            ),
        };
        return if status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::FORBIDDEN
            || status.is_server_error()
        {
            FetchOutcome::Offline(message)
        } else {
            FetchOutcome::Error(message)
        };
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MANIFEST_RESPONSE_BYTES as u64)
    {
        return FetchOutcome::Error(
            "The release manifest response exceeds the supported 256 KiB limit.".to_owned(),
        );
    }
    let mut response = response;
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_RESPONSE_BYTES {
                    return FetchOutcome::Error(
                        "The release manifest response exceeds the supported 256 KiB limit."
                            .to_owned(),
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                return FetchOutcome::Offline(format!(
                    "The launcher update check was interrupted before the release manifest finished: {error}. Try again later; installed versions remain playable."
                ));
            }
        }
    }
    match String::from_utf8(body) {
        Ok(text) => FetchOutcome::Body(text),
        Err(_) => FetchOutcome::Error(
            "The release manifest response was not valid UTF-8 JSON.".to_owned(),
        ),
    }
}

pub fn load_trusted_update_keys() -> Result<TrustedUpdateKeys, UpdateVerificationError> {
    TrustedUpdateKeys::parse(TRUSTED_UPDATE_KEYS_JSON)
}

pub fn manifest_url_for_check() -> String {
    env::var(MANIFEST_URL_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_MANIFEST_URL.to_owned())
}

fn update_log_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).updater_log_file()
}

fn rollback_notice_path(root: &Path) -> PathBuf {
    LauncherLayout::new(root).rollback_notice_file(ROLLBACK_NOTICE_FILE)
}

fn append_updater_log(root: &Path, message: &str) {
    let _ = append_line(
        &update_log_path(root),
        &format!("[{}] {message}", Utc::now().to_rfc3339()),
    );
}

pub fn read_last_rollback_notice(root: &Path) -> Option<RollbackNotice> {
    let bytes = fs::read(rollback_notice_path(root)).ok()?;
    let notice: RollbackNotice = serde_json::from_slice(&bytes).ok()?;
    (notice.schema_version == ROLLBACK_NOTICE_SCHEMA_VERSION && notice.restored_previous)
        .then_some(notice)
}

fn launcher_update_error(
    code: &str,
    message: impl Into<String>,
    retryable: bool,
) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn launcher_update_required_bytes(asset_size_bytes: u64) -> u64 {
    asset_size_bytes.saturating_add(UPDATE_STAGING_HEADROOM_BYTES)
}

fn launcher_update_space_error(
    root: &Path,
    required_bytes: u64,
    available_bytes: u64,
) -> Option<SessionCommandError> {
    if available_bytes >= required_bytes {
        return None;
    }
    let message = format!(
        "Not enough free disk space in {}: about {} is required to stage the launcher update (download plus {} safety headroom), but only {} is available. Free space or choose another launcher folder, then try again.",
        root.display(),
        crate::disk_space::format_gb(required_bytes),
        crate::disk_space::format_gb(UPDATE_STAGING_HEADROOM_BYTES),
        crate::disk_space::format_gb(available_bytes),
    );
    let shortfall = crate::disk_space::DiskSpaceShortfall::new(
        root,
        Some(required_bytes),
        Some(available_bytes),
        None,
        message.clone(),
    );
    let mut error = launcher_update_error("insufficient_disk_space", message, true);
    error.detail = Some(shortfall.requirement_summary());
    Some(error)
}

fn ensure_launcher_update_space(
    root: &Path,
    asset_size_bytes: u64,
) -> Result<(), SessionCommandError> {
    let required = launcher_update_required_bytes(asset_size_bytes);
    let available = crate::disk_space::available_bytes(root).map_err(|error| {
        launcher_update_error(
            "launcher_update_space_check_failed",
            format!(
                "OpenWF could not check free disk space for the launcher update in {}: {error}",
                root.display()
            ),
            true,
        )
    })?;
    if let Some(error) = launcher_update_space_error(root, required, available) {
        return Err(error);
    }
    Ok(())
}

/// Shared refusal policy for both explicit download and apply commands.
pub fn ensure_launcher_update_not_blocked(
    jobs_active: bool,
    session_active: bool,
) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(launcher_update_error(
            "launcher_update_jobs_active",
            "Wait for the active download or setup job to finish before changing the launcher executable.",
            true,
        ));
    }
    if session_active {
        return Err(launcher_update_error(
            "launcher_update_session_active",
            "Stop the active OpenWF game session before downloading or installing a launcher update. No game or server process was touched.",
            true,
        ));
    }
    Ok(())
}

pub fn update_stage_directory(root: &Path, version: &str) -> PathBuf {
    LauncherLayout::new(root).updates_cache_dir().join(version)
}

/// Remove helper executables left behind by an interrupted apply. Running
/// helpers cannot be removed on Windows and are simply left for the next run.
pub fn prune_stale_update_helpers(root: &Path) {
    prune_stale_update_helpers_with_active_helpers(root, other_active_update_helper_count(root));
}

fn prune_stale_update_helpers_with_active_helpers(
    root: &Path,
    other_helpers: Result<usize, String>,
) {
    let updates_dir = LauncherLayout::new(root).updates_cache_dir();
    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return;
    };
    let mut targets = Vec::new();
    let mut journals = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("apply-") && name.ends_with(".helper.exe") {
            let path = entry.path();
            if !regular_file(&path) {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => append_updater_log(
                    root,
                    &format!("Pruned stale update helper {}.", path.display()),
                ),
                Err(error) => append_updater_log(
                    root,
                    &format!(
                        "Could not prune stale update helper {}: {error}",
                        path.display()
                    ),
                ),
            }
            continue;
        }
        if !name.starts_with("apply-") || !name.ends_with(".json") {
            continue;
        }
        let Some(journal) = read_update_journal(&entry.path()) else {
            continue;
        };
        if normalize_comparable_path(Path::new(&journal.launcher_root))
            != normalize_comparable_path(root)
        {
            continue;
        }
        let target = PathBuf::from(&journal.target_executable);
        if !target.is_absolute()
            || target
                .extension()
                .and_then(OsStr::to_str)
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe"))
        {
            continue;
        }
        targets.push(target.clone());
        journals.push((target, journal));
    }
    match other_helpers {
        Ok(0) => prune_succeeded_rollback_copies(&journals, root),
        Ok(_) => {
            append_updater_log(
                root,
                "Skipping stale rollback and .incoming cleanup while another update helper is active.",
            );
            return;
        }
        Err(error) => {
            append_updater_log(
                root,
                &format!(
                    "Skipping stale rollback and .incoming cleanup because active update helpers could not be checked: {error}"
                ),
            );
            return;
        }
    }
    if let Ok(current) = env::current_exe() {
        targets.push(current);
    }
    targets.sort();
    targets.dedup();
    for target in targets {
        prune_stale_incoming(&target, root);
    }
}

fn prune_succeeded_rollback_copies(journals: &[(PathBuf, UpdateApplyJournal)], root: &Path) {
    let mut newest_by_target: HashMap<String, (DateTime<Utc>, bool, PathBuf)> = HashMap::new();
    let mut invalid_targets = HashSet::new();
    for (target, journal) in journals {
        let key = normalize_comparable_path(target);
        let Ok(created_at) = DateTime::parse_from_rfc3339(&journal.created_at) else {
            invalid_targets.insert(key);
            continue;
        };
        let created_at = created_at.with_timezone(&Utc);
        let succeeded = journal.status == "succeeded";
        match newest_by_target.get_mut(&key) {
            Some((newest_at, newest_succeeded, _)) if created_at < *newest_at => {}
            Some((newest_at, newest_succeeded, newest_target)) if created_at == *newest_at => {
                *newest_succeeded = *newest_succeeded && succeeded;
                *newest_target = target.clone();
            }
            Some((newest_at, newest_succeeded, newest_target)) => {
                *newest_at = created_at;
                *newest_succeeded = succeeded;
                *newest_target = target.clone();
            }
            None => {
                newest_by_target.insert(key, (created_at, succeeded, target.clone()));
            }
        }
    }
    for (key, (_, succeeded, target)) in newest_by_target {
        if invalid_targets.contains(&key) || !succeeded {
            continue;
        }
        let rollback = rollback_path_for(&target);
        if regular_file(&rollback) {
            match fs::remove_file(&rollback) {
                Ok(()) => append_updater_log(
                    root,
                    &format!(
                        "Pruned leftover rollback copy {} from a succeeded update.",
                        rollback.display()
                    ),
                ),
                Err(error) => append_updater_log(
                    root,
                    &format!(
                        "Could not prune leftover rollback copy {}: {error}",
                        rollback.display()
                    ),
                ),
            }
        }
    }
}

fn read_update_journal(path: &Path) -> Option<UpdateApplyJournal> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(path, &metadata)
        || metadata.len() > MAX_JOURNAL_BYTES
    {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let journal: UpdateApplyJournal = serde_json::from_slice(&bytes).ok()?;
    (journal.schema_version == APPLY_JOURNAL_SCHEMA_VERSION).then_some(journal)
}

fn normalize_comparable_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{rest}");
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_owned();
    }
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_ascii_lowercase()
}

fn incoming_path_for(target: &Path) -> PathBuf {
    let mut incoming_name = target.as_os_str().to_os_string();
    incoming_name.push(".incoming");
    PathBuf::from(incoming_name)
}

fn prune_stale_incoming(target: &Path, root: &Path) {
    let incoming = incoming_path_for(target);
    let metadata = match fs::symlink_metadata(&incoming) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            append_updater_log(
                root,
                &format!(
                    "Could not inspect stale .incoming launcher copy {}: {error}",
                    incoming.display()
                ),
            );
            return;
        }
    };
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(&incoming, &metadata)
    {
        return;
    }
    match fs::remove_file(&incoming) {
        Ok(()) => append_updater_log(
            root,
            &format!(
                "Pruned stale cross-volume launcher copy {}.",
                incoming.display()
            ),
        ),
        Err(error) => append_updater_log(
            root,
            &format!(
                "Could not prune stale cross-volume launcher copy {}: {error}",
                incoming.display()
            ),
        ),
    }
}

fn ensure_incoming_available(
    incoming: &Path,
    root: &Path,
    other_helper_active: bool,
) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(incoming) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect a previous .incoming launcher copy: {error}"
            ));
        }
    };
    if other_helper_active {
        return Err(
            "another update helper is active and a previous .incoming launcher copy already exists"
                .to_owned(),
        );
    }
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(incoming, &metadata)
    {
        return Err("a previous .incoming launcher path is not a regular file".to_owned());
    }
    fs::remove_file(incoming).map_err(|error| {
        format!(
            "could not remove stale .incoming launcher copy {}: {error}",
            incoming.display()
        )
    })?;
    append_updater_log(
        root,
        &format!(
            "Removed stale cross-volume launcher copy {} before staging a fresh swap.",
            incoming.display()
        ),
    );
    Ok(())
}

#[cfg(windows)]
fn process_image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length);
        CloseHandle(handle);
        if ok == 0 || length == 0 {
            None
        } else {
            buffer.truncate(length as usize);
            Some(String::from_utf16_lossy(&buffer))
        }
    }
}

#[cfg(windows)]
fn active_update_helper_pids(root: &Path) -> Result<Vec<u32>, String> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let updates = normalize_comparable_path(&LauncherLayout::new(root).updates_cache_dir());
    let prefix = format!("{updates}\\");
    let mut pids = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "could not enumerate processes: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..std::mem::zeroed()
        };
        if Process32FirstW(snapshot, &mut entry) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(snapshot);
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(pids)
            } else {
                Err(format!("could not enumerate processes: {error}"))
            };
        }
        loop {
            let name: String = {
                let units = &entry.szExeFile;
                let end = units
                    .iter()
                    .position(|unit| *unit == 0)
                    .unwrap_or(units.len());
                String::from_utf16_lossy(&units[..end])
            };
            if name.starts_with("apply-")
                && name.ends_with(".helper.exe")
                && let Some(image) = process_image_path(entry.th32ProcessID)
            {
                let normalized = normalize_comparable_path(Path::new(&image));
                if normalized.starts_with(&prefix) {
                    pids.push(entry.th32ProcessID);
                }
            }
            if Process32NextW(snapshot, &mut entry) == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                    CloseHandle(snapshot);
                    return Err(format!("could not enumerate processes: {error}"));
                }
                break;
            }
        }
        CloseHandle(snapshot);
    }
    Ok(pids)
}

#[cfg(not(windows))]
fn active_update_helper_pids(_root: &Path) -> Result<Vec<u32>, String> {
    Ok(Vec::new())
}

fn other_active_update_helper_count(root: &Path) -> Result<usize, String> {
    let current = std::process::id();
    Ok(active_update_helper_pids(root)?
        .into_iter()
        .filter(|pid| *pid != current)
        .count())
}

fn staged_envelope_path(root: &Path, version: &str) -> PathBuf {
    update_stage_directory(root, version).join(STAGED_ENVELOPE_FILE)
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

struct StagedPayload {
    executable_path: PathBuf,
    envelope_path: PathBuf,
    size_bytes: u64,
    sha256: String,
}

fn staged_invalid(message: impl Into<String>) -> SessionCommandError {
    launcher_update_error("launcher_update_staged_invalid", message.into(), true)
}

/// Recheck the signed envelope on disk, the exact asset size, and its SHA-256.
fn verify_staged_payload(
    root: &Path,
    pending: &PendingOffer,
    current_version: &str,
) -> Result<StagedPayload, SessionCommandError> {
    let verified = verify_signed_release(&pending.envelope, &pending.keys, current_version)
        .map_err(|error| {
            staged_invalid(format!(
                "The remembered launcher release no longer passes verification: {}",
                error.message
            ))
        })?;
    if verified.manifest != pending.manifest {
        return Err(staged_invalid(
            "The verified launcher manifest no longer matches the offered release.",
        ));
    }
    let stage_dir = update_stage_directory(root, &verified.manifest.version);
    let envelope_path = stage_dir.join(STAGED_ENVELOPE_FILE);
    let executable_path = stage_dir.join(&verified.manifest.asset.file_name);
    if !regular_directory(&stage_dir) {
        return Err(staged_invalid(
            "No regular launcher update staging folder exists for the offered version.",
        ));
    }
    if !regular_file(&envelope_path) {
        return Err(staged_invalid(
            "The staged signed release envelope is missing or not a regular file.",
        ));
    }
    let envelope_bytes = fs::read(&envelope_path).map_err(|error| {
        staged_invalid(format!(
            "Could not read the staged release envelope: {error}"
        ))
    })?;
    if envelope_bytes.len() > MAX_MANIFEST_RESPONSE_BYTES {
        return Err(staged_invalid(
            "The staged signed release envelope is too large.",
        ));
    }
    let staged_envelope: SignedReleaseEnvelope =
        serde_json::from_slice(&envelope_bytes).map_err(|error| {
            staged_invalid(format!("The staged release envelope is malformed: {error}"))
        })?;
    if staged_envelope != pending.envelope {
        return Err(staged_invalid(
            "The staged signed release envelope is not byte-for-byte the verified offer.",
        ));
    }
    let staged_release = verify_signed_release(&staged_envelope, &pending.keys, current_version)
        .map_err(|error| {
            staged_invalid(format!(
                "The staged Ed25519 release signature is not valid: {}",
                error.message
            ))
        })?;
    if staged_release.manifest != pending.manifest {
        return Err(staged_invalid(
            "The staged signed release does not match the offered manifest.",
        ));
    }
    let metadata = fs::symlink_metadata(&executable_path)
        .map_err(|_| staged_invalid("The staged launcher executable is missing."))?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(&executable_path, &metadata)
    {
        return Err(staged_invalid(
            "The staged launcher executable is not a regular file.",
        ));
    }
    if metadata.len() != verified.manifest.asset.size_bytes {
        return Err(staged_invalid(format!(
            "The staged launcher executable is {} bytes, expected {}.",
            metadata.len(),
            verified.manifest.asset.size_bytes
        )));
    }
    let actual_sha256 = sha256_file(&executable_path).map_err(|error| {
        staged_invalid(format!(
            "Could not hash the staged launcher executable: {error}"
        ))
    })?;
    if !actual_sha256.eq_ignore_ascii_case(&verified.manifest.asset.sha256) {
        return Err(staged_invalid(format!(
            "The staged launcher executable SHA-256 is {actual_sha256}, expected {}.",
            verified.manifest.asset.sha256
        )));
    }
    // Re-read the signed envelope after hashing so "ready to apply" is only
    // returned after a final signature verification against the on-disk bytes.
    let final_bytes = fs::read(&envelope_path).map_err(|error| {
        staged_invalid(format!(
            "Could not re-read the staged release envelope: {error}"
        ))
    })?;
    let final_envelope: SignedReleaseEnvelope =
        serde_json::from_slice(&final_bytes).map_err(|_| {
            staged_invalid("The staged release envelope changed after download verification.")
        })?;
    verify_signed_release(&final_envelope, &pending.keys, current_version).map_err(|error| {
        staged_invalid(format!(
            "Final Ed25519 verification before marking the update ready failed: {}",
            error.message
        ))
    })?;
    Ok(StagedPayload {
        executable_path,
        envelope_path,
        size_bytes: metadata.len(),
        sha256: actual_sha256.to_ascii_lowercase(),
    })
}

async fn download_launcher_update_worker(
    root: &Path,
    pending: &PendingOffer,
    current_version: &str,
    handle: &JobHandle,
) -> Result<StagedLauncherUpdate, SessionCommandError> {
    let verified = verify_signed_release(&pending.envelope, &pending.keys, current_version)
        .map_err(|error| {
            launcher_update_error(
                "launcher_update_not_available",
                format!(
                    "The offered launcher release is no longer valid: {}",
                    error.message
                ),
                true,
            )
        })?;
    if verified.manifest != pending.manifest {
        return Err(launcher_update_error(
            "launcher_update_not_available",
            "The verified launcher offer changed before download started.",
            true,
        ));
    }
    let manifest = &verified.manifest;
    ensure_launcher_update_space(root, manifest.asset.size_bytes)?;
    let stage_dir = update_stage_directory(root, &manifest.version);
    if stage_dir.exists() && !regular_directory(&stage_dir) {
        return Err(launcher_update_error(
            "launcher_update_staging_failed",
            "The launcher update staging path exists but is not a regular folder.",
            false,
        ));
    }
    fs::create_dir_all(&stage_dir).map_err(|error| {
        launcher_update_error(
            "launcher_update_staging_failed",
            format!("Could not create the launcher update staging folder: {error}"),
            true,
        )
    })?;
    let mut envelope_bytes = serde_json::to_vec_pretty(&pending.envelope).map_err(|error| {
        launcher_update_error(
            "launcher_update_staging_failed",
            format!("Could not serialize the verified signed release envelope: {error}"),
            false,
        )
    })?;
    envelope_bytes.push(b'\n');
    atomic_write(
        &staged_envelope_path(root, &manifest.version),
        &envelope_bytes,
    )
    .map_err(|error| {
        launcher_update_error(
            "launcher_update_staging_failed",
            format!("Could not save the signed release envelope in staging: {error}"),
            true,
        )
    })?;
    let destination = stage_dir.join(&manifest.asset.file_name);
    handle.update(
        "downloading",
        format!("Downloading OpenWF-Launcher v{}", manifest.version),
        Some(0),
        Some(manifest.asset.size_bytes),
    );
    let request = DownloadRequest {
        url: manifest.asset.url.clone(),
        destination: destination.clone(),
        expected_size: Some(manifest.asset.size_bytes),
        expected_sha256: Some(manifest.asset.sha256.to_ascii_lowercase()),
    };
    let cancel = handle.cancel_flag();
    let download_result = download(&request, Some(&cancel), |progress| {
        handle.update(
            "downloading",
            format!("Downloading OpenWF-Launcher v{}", manifest.version),
            Some(progress.bytes_done),
            progress.bytes_total.or(Some(manifest.asset.size_bytes)),
        );
    })
    .await;
    if let Err(error) = download_result {
        if error.is_cancelled() || handle.is_cancelled() {
            return Err(launcher_update_error(
                "launcher_update_cancelled",
                "Launcher update download was paused or cancelled; verified partial bytes can be resumed.",
                true,
            ));
        }
        return Err(launcher_update_error(
            "launcher_update_download_failed",
            format!("Could not download the launcher update: {error}"),
            error.retryable,
        ));
    }
    if handle.is_cancelled() {
        return Err(launcher_update_error(
            "launcher_update_cancelled",
            "Launcher update download was paused or cancelled.",
            true,
        ));
    }
    handle.update(
        "verifying",
        format!(
            "Verifying OpenWF-Launcher v{} signature and SHA-256",
            manifest.version
        ),
        Some(manifest.asset.size_bytes),
        Some(manifest.asset.size_bytes),
    );
    let staged = verify_staged_payload(root, pending, current_version)?;
    Ok(StagedLauncherUpdate {
        version: manifest.version.clone(),
        executable_name: manifest.asset.file_name.clone(),
        executable_path: staged.executable_path.to_string_lossy().into_owned(),
        size_bytes: staged.size_bytes,
        sha256: staged.sha256,
        manifest_path: staged.envelope_path.to_string_lossy().into_owned(),
        ready: true,
    })
}

fn log_id() -> String {
    Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string()
}

fn random_handshake_token() -> String {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut token = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut token, "{byte:02x}");
    }
    token
}

fn valid_hex_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_handshake_token(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn path_text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "path is not valid UTF-8".to_owned())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateApplyJournal {
    schema_version: u32,
    status: String,
    parent_pid: u32,
    target_executable: String,
    staged_executable: String,
    staged_size_bytes: u64,
    staged_sha256: String,
    target_sha256: String,
    failed_update_version: String,
    handshake_path: String,
    handshake_token: String,
    launcher_root: String,
    created_at: String,
}

fn rollback_path_for(target: &Path) -> PathBuf {
    let mut value = target.as_os_str().to_os_string();
    value.push(".rollback");
    PathBuf::from(value)
}

struct PreparedApply {
    receipt: ApplyUpdateReceipt,
}

/// Verify staged bytes, write the apply journal, copy the known-good helper
/// code, and launch it hidden. The caller exits the GUI only after this works.
fn prepare_launcher_update_apply(
    root: &Path,
    target_exe: &Path,
    helper_source_exe: &Path,
    pending: &PendingOffer,
    current_version: &str,
) -> Result<PreparedApply, SessionCommandError> {
    let staged = verify_staged_payload(root, pending, current_version)?;
    if !target_exe.is_absolute()
        || target_exe
            .extension()
            .and_then(OsStr::to_str)
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe"))
        || !regular_file(target_exe)
    {
        return Err(launcher_update_error(
            "launcher_update_target_invalid",
            "The running launcher executable is not a regular absolute .exe path.",
            false,
        ));
    }
    if !helper_source_exe.is_absolute() || !regular_file(helper_source_exe) {
        return Err(launcher_update_error(
            "launcher_update_helper_invalid",
            "The current launcher executable cannot be copied for the update helper.",
            false,
        ));
    }
    let rollback = rollback_path_for(target_exe);
    if rollback.exists() {
        return Err(launcher_update_error(
            "launcher_update_rollback_exists",
            format!(
                "A previous rollback copy already exists at {}. Keep it for recovery and remove it only after confirming the current launcher works.",
                rollback.display()
            ),
            false,
        ));
    }
    let stage = update_stage_directory(root, &pending.manifest.version);
    if !regular_directory(&stage) {
        return Err(staged_invalid(
            "The verified staging directory disappeared before apply.",
        ));
    }
    let updates_dir = LauncherLayout::new(root).updates_cache_dir();
    fs::create_dir_all(&updates_dir).map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("Could not prepare the launcher update helper folder: {error}"),
            true,
        )
    })?;
    let base = format!("apply-{}", log_id());
    let mut suffix = 0_u32;
    let (journal_path, helper_path, handshake_path) = loop {
        let stem = if suffix == 0 {
            base.clone()
        } else {
            format!("{base}-{suffix}")
        };
        let journal = updates_dir.join(format!("{stem}.json"));
        let helper = updates_dir.join(format!("{stem}.helper.exe"));
        let handshake = stage.join(format!("{stem}.token"));
        if !journal.exists() && !helper.exists() && !handshake.exists() {
            break (journal, helper, handshake);
        }
        suffix = suffix.saturating_add(1);
        if suffix > 1000 {
            return Err(launcher_update_error(
                "launcher_update_apply_failed",
                "Could not allocate unique launcher update journal names.",
                true,
            ));
        }
    };
    let target_text = path_text(target_exe).map_err(|_| {
        launcher_update_error(
            "launcher_update_target_invalid",
            "The current launcher executable path is not valid UTF-8.",
            false,
        )
    })?;
    let staged_text = path_text(&staged.executable_path).map_err(|_| {
        launcher_update_error(
            "launcher_update_staged_invalid",
            "The staged launcher executable path is not valid UTF-8.",
            true,
        )
    })?;
    let handshake_text = path_text(&handshake_path).map_err(|_| {
        launcher_update_error(
            "launcher_update_apply_failed",
            "The update handshake path is not valid UTF-8.",
            true,
        )
    })?;
    let root_text = path_text(root).map_err(|_| {
        launcher_update_error(
            "launcher_update_apply_failed",
            "The launcher folder path is not valid UTF-8.",
            true,
        )
    })?;
    let target_sha256 = sha256_file(target_exe).map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("Could not hash the current launcher executable: {error}"),
            true,
        )
    })?;
    let journal = UpdateApplyJournal {
        schema_version: APPLY_JOURNAL_SCHEMA_VERSION,
        status: "pending".to_owned(),
        parent_pid: std::process::id(),
        target_executable: target_text,
        staged_executable: staged_text,
        staged_size_bytes: staged.size_bytes,
        staged_sha256: staged.sha256,
        target_sha256: target_sha256.to_ascii_lowercase(),
        failed_update_version: pending.manifest.version.clone(),
        handshake_path: handshake_text,
        handshake_token: random_handshake_token(),
        launcher_root: root_text,
        created_at: Utc::now().to_rfc3339(),
    };
    let mut journal_bytes = serde_json::to_vec_pretty(&journal).map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("Could not serialize the update journal: {error}"),
            false,
        )
    })?;
    journal_bytes.push(b'\n');
    atomic_write(&journal_path, &journal_bytes).map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("Could not write the update journal: {error}"),
            true,
        )
    })?;
    fs::copy(helper_source_exe, &helper_path).map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!(
                "Could not copy the current launcher executable into update helper staging: {error}"
            ),
            true,
        )
    })?;
    let source_len = fs::metadata(helper_source_exe)
        .map_err(|error| {
            launcher_update_error(
                "launcher_update_apply_failed",
                format!("Could not inspect the current launcher executable: {error}"),
                true,
            )
        })?
        .len();
    if fs::metadata(&helper_path)
        .map_err(|error| {
            launcher_update_error(
                "launcher_update_apply_failed",
                format!("Could not inspect the staged update helper: {error}"),
                true,
            )
        })?
        .len()
        != source_len
    {
        return Err(launcher_update_error(
            "launcher_update_apply_failed",
            "The staged update helper copy did not have the expected byte length.",
            true,
        ));
    }
    let mut command = Command::new(&helper_path);
    command
        .arg(APPLY_UPDATE_ARG)
        .arg(&journal_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = command.spawn().map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("Could not launch the hidden launcher update helper: {error}"),
            true,
        )
    })?;
    append_updater_log(
        root,
        &format!(
            "Prepared launcher update to v{}; journal {}; helper PID {}.",
            pending.manifest.version,
            journal_path.display(),
            child.id()
        ),
    );
    Ok(PreparedApply {
        receipt: ApplyUpdateReceipt {
            version: pending.manifest.version.clone(),
            journal_path: journal_path.to_string_lossy().into_owned(),
            helper_pid: child.id(),
        },
    })
}

fn current_launcher_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
pub async fn check_launcher_update(
    paths: State<'_, Arc<AppPaths>>,
    updater: State<'_, Arc<LauncherUpdater>>,
) -> Result<LauncherUpdateStatus, SessionCommandError> {
    let root = paths.root();
    let manifest_url = manifest_url_for_check();
    let current_version = current_launcher_version();
    let keys = match load_trusted_update_keys() {
        Ok(keys) => keys,
        Err(error) => {
            return Ok(LauncherUpdateStatus {
                current_version: current_version.to_owned(),
                channel: openwf_core::updates::CHANNEL_STABLE,
                state: LauncherUpdateState::Error,
                offer: None,
                message: format!(
                    "Trusted launcher update keys are invalid: {}",
                    error.message
                ),
                last_rollback_notice: read_last_rollback_notice(&root),
                staged_ready: false,
            });
        }
    };
    Ok(updater
        .inner()
        .check(&root, &manifest_url, current_version, &keys)
        .await)
}

#[tauri::command]
pub fn get_last_launcher_rollback_notice(
    paths: State<'_, Arc<AppPaths>>,
) -> Option<RollbackNotice> {
    read_last_rollback_notice(&paths.root())
}

#[tauri::command]
pub async fn start_launcher_update_download(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
    updater: State<'_, Arc<LauncherUpdater>>,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "downloading a launcher update")?;
    sessions.reap_exited_game().await;
    ensure_launcher_update_not_blocked(jobs.has_active(), sessions.is_occupied().await)?;
    let root = paths.root();
    let current_version = current_launcher_version();
    let pending = updater.pending_offer().ok_or_else(|| {
        launcher_update_error(
            "launcher_update_not_available",
            "Check for launcher updates successfully before downloading. No unverified release is ever downloaded.",
            true,
        )
    })?;
    let verified = verify_signed_release(&pending.envelope, &pending.keys, current_version)
        .map_err(|error| {
            launcher_update_error(
                "launcher_update_not_available",
                format!(
                    "The offered launcher release did not pass verification: {}",
                    error.message
                ),
                true,
            )
        })?;
    if verified.manifest != pending.manifest {
        return Err(launcher_update_error(
            "launcher_update_not_available",
            "The offered launcher release changed before download started.",
            true,
        ));
    }
    ensure_launcher_update_space(&root, verified.manifest.asset.size_bytes)?;
    let Some(job) =
        jobs.try_create_exclusive(UPDATE_JOB_KIND, &verified.manifest.version, None, true)
    else {
        return Err(launcher_update_error(
            "launcher_update_jobs_active",
            "Wait for the active download or setup job to finish before changing the launcher executable.",
            true,
        ));
    };
    let handle = job.clone();
    let worker_root = root.clone();
    let worker_pending = pending.clone();
    tauri::async_runtime::spawn(async move {
        handle.update(
            "starting",
            format!(
                "Preparing verified launcher update download for v{}",
                worker_pending.manifest.version
            ),
            Some(0),
            Some(worker_pending.manifest.asset.size_bytes),
        );
        match download_launcher_update_worker(
            &worker_root,
            &worker_pending,
            current_version,
            &handle,
        )
        .await
        {
            Ok(receipt) => {
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                handle.succeed(
                    result,
                    "Launcher update downloaded, size-checked, and signature-verified",
                );
            }
            Err(error) if handle.is_cancelled() || error.code == "launcher_update_cancelled" => {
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

#[tauri::command]
pub async fn apply_staged_launcher_update(
    app: AppHandle,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
    updater: State<'_, Arc<LauncherUpdater>>,
) -> Result<ApplyUpdateReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "applying a launcher update")?;
    let mut apply_guard = updater.begin_apply().ok_or_else(|| {
        launcher_update_error(
            "launcher_update_busy",
            "A launcher update is already being prepared. Wait for the launcher to restart.",
            false,
        )
    })?;
    sessions.reap_exited_game().await;
    ensure_launcher_update_not_blocked(jobs.has_active(), sessions.is_occupied().await)?;
    let Ok(_maintenance) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return Err(launcher_update_error(
            "launcher_update_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    let root = paths.root();
    let current_version = current_launcher_version();
    let pending = updater.pending_offer().ok_or_else(|| {
        launcher_update_error(
            "launcher_update_not_available",
            "Check for launcher updates again before installing a staged release.",
            true,
        )
    })?;
    let target_exe = env::current_exe().map_err(|error| {
        launcher_update_error(
            "launcher_update_target_invalid",
            format!(
                "Could not locate the running launcher executable for safe replacement: {error}"
            ),
            false,
        )
    })?;
    let helper_source = target_exe.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_launcher_update_apply(
            &root,
            &target_exe,
            &helper_source,
            &pending,
            current_version,
        )
    })
    .await
    .map_err(|error| {
        launcher_update_error(
            "launcher_update_apply_failed",
            format!("The launcher update preparation worker stopped unexpectedly: {error}"),
            true,
        )
    })??;
    // Keep the re-entry guard latched while Tauri exits this process.
    apply_guard.keep_until_process_exit();
    app.exit(0);
    Ok(prepared.receipt)
}

fn argument_path(args: &[OsString], flag: &str) -> Result<Option<PathBuf>, String> {
    let mut found = None;
    let mut index = 0;
    while index < args.len() {
        if args[index] == OsStr::new(flag) {
            if found.is_some() {
                return Err(format!("{flag} was supplied more than once"));
            }
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("{flag} requires a path"))?;
            if value.is_empty() {
                return Err(format!("{flag} requires a non-empty path"));
            }
            found = Some(PathBuf::from(value));
            index += 2;
        } else {
            index += 1;
        }
    }
    Ok(found)
}

/// Call after the application's basic startup initialization has succeeded.
///
/// The helper passes a random token in the process environment and only the
/// handshake file path as an argument. This atomically acknowledges that the
/// new launcher reached normal startup. Missing or malformed token material is
/// an error so the new process exits and the helper rolls back instead of
/// leaving an unacknowledged GUI running over a replacement in progress.
pub fn acknowledge_update_handshake_if_requested() -> Result<bool, String> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let Some(path) = argument_path(&args, UPDATE_HANDSHAKE_ARG)? else {
        return Ok(false);
    };
    let token = env::var(HANDSHAKE_TOKEN_ENV)
        .map_err(|_| format!("{UPDATE_HANDSHAKE_ARG} requires {HANDSHAKE_TOKEN_ENV}"))?;
    acknowledge_update_handshake(&path, &token)?;
    Ok(true)
}

fn acknowledge_update_handshake(path: &Path, token: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("The update handshake path must be absolute.".to_owned());
    }
    if !valid_handshake_token(token) {
        return Err("The update handshake token must be 64 hexadecimal characters.".to_owned());
    }
    atomic_write(path, token.as_bytes())
        .map_err(|error| format!("Could not write the update handshake acknowledgment: {error}"))
}

/// Main-program entry point for the UI-free helper mode.
///
/// Returns `None` for normal launcher startup. Returns `Some(exit_code)` when
/// this process was explicitly invoked as `--openwf-apply-update <journal>`.
pub fn run_update_helper_if_requested() -> Option<i32> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    if args.first().map(OsString::as_os_str) != Some(OsStr::new(APPLY_UPDATE_ARG)) {
        return None;
    }
    if args.len() != 2 {
        return Some(HELPER_EXIT_MALFORMED_JOURNAL);
    }
    Some(run_update_helper_from_journal(Path::new(&args[1])))
}

#[derive(Clone, Copy)]
struct HelperPolicy {
    allow_scripts: bool,
    parent_exit_timeout: Duration,
    show_error_message_box: bool,
}

impl HelperPolicy {
    const fn production() -> Self {
        Self {
            allow_scripts: false,
            parent_exit_timeout: PARENT_EXIT_TIMEOUT,
            show_error_message_box: true,
        }
    }
}

fn helper_executable_extension_valid(path: &Path, policy: HelperPolicy) -> bool {
    match path.extension().and_then(OsStr::to_str) {
        Some(extension) if extension.eq_ignore_ascii_case("exe") => true,
        Some(extension)
            if policy.allow_scripts
                && (extension.eq_ignore_ascii_case("cmd")
                    || extension.eq_ignore_ascii_case("bat")) =>
        {
            true
        }
        _ => false,
    }
}

fn validate_helper_paths(
    journal: &UpdateApplyJournal,
    policy: HelperPolicy,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf, PathBuf), String> {
    if journal.schema_version != APPLY_JOURNAL_SCHEMA_VERSION {
        return Err("unsupported update journal schema".to_owned());
    }
    if journal.parent_pid == 0 {
        return Err("update journal parentPid is invalid".to_owned());
    }
    ReleaseVersion::parse(&journal.failed_update_version)
        .map_err(|_| "update journal failedUpdateVersion is not strict X.Y.Z".to_owned())?;
    if journal.staged_size_bytes == 0 {
        return Err("update journal stagedSizeBytes must be positive".to_owned());
    }
    if !valid_hex_digest(&journal.staged_sha256) || !valid_hex_digest(&journal.target_sha256) {
        return Err("update journal contains invalid SHA-256 material".to_owned());
    }
    if !valid_handshake_token(&journal.handshake_token) {
        return Err("update journal handshake token is invalid".to_owned());
    }
    if [
        &journal.target_executable,
        &journal.staged_executable,
        &journal.handshake_path,
        &journal.launcher_root,
    ]
    .into_iter()
    .any(|value| value.is_empty() || value.contains('\0') || !Path::new(value).is_absolute())
    {
        return Err("update journal paths must be absolute and non-empty".to_owned());
    }
    let root = PathBuf::from(&journal.launcher_root);
    let target = PathBuf::from(&journal.target_executable);
    let staged = PathBuf::from(&journal.staged_executable);
    let handshake = PathBuf::from(&journal.handshake_path);
    if !helper_executable_extension_valid(&target, policy)
        || !helper_executable_extension_valid(&staged, policy)
    {
        return Err("update journal executable paths must be regular .exe files".to_owned());
    }
    if journal
        .target_executable
        .eq_ignore_ascii_case(&journal.staged_executable)
    {
        return Err("update journal target and staged executable are identical".to_owned());
    }
    let updates_dir = LauncherLayout::new(&root).updates_cache_dir();
    if !regular_directory(&updates_dir) {
        return Err("update journal Launcher\\cache\\updates folder is missing".to_owned());
    }
    let canonical_updates = fs::canonicalize(&updates_dir)
        .map_err(|error| format!("resolve update cache folder: {error}"))?;
    let canonical_staged =
        fs::canonicalize(&staged).map_err(|error| format!("resolve staged executable: {error}"))?;
    if !canonical_staged.starts_with(&canonical_updates) {
        return Err("staged executable is outside the Launcher\\cache\\updates folder".to_owned());
    }
    let handshake_parent = handshake
        .parent()
        .ok_or_else(|| "handshake path has no parent folder".to_owned())?;
    let canonical_handshake_parent = fs::canonicalize(handshake_parent)
        .map_err(|error| format!("resolve handshake parent folder: {error}"))?;
    if !canonical_handshake_parent.starts_with(&canonical_updates) {
        return Err(
            "handshake token path is outside the Launcher\\cache\\updates folder".to_owned(),
        );
    }
    if handshake.exists() {
        return Err("a stale update handshake token file already exists".to_owned());
    }
    if !regular_file(&target) {
        return Err("target executable is missing or not a regular file".to_owned());
    }
    if !regular_file(&staged) {
        return Err("staged executable is missing or not a regular file".to_owned());
    }
    let rollback = rollback_path_for(&target);
    if rollback.exists() {
        return Err(format!(
            "rollback path already exists: {}",
            rollback.display()
        ));
    }
    Ok((root, target, staged, handshake, rollback))
}

fn mark_journal_status(path: &Path, journal: &mut UpdateApplyJournal, status: &str) {
    journal.status = status.to_owned();
    if let Ok(mut bytes) = serde_json::to_vec_pretty(journal) {
        bytes.push(b'\n');
        let _ = atomic_write(path, &bytes);
    }
}

#[cfg(windows)]
fn wait_for_process_exit(pid: u32, timeout: Duration) -> Result<bool, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

    const SYNCHRONIZE: u32 = 0x0010_0000;
    if pid == 0 {
        return Ok(true);
    }
    // SAFETY: OpenProcess returns an owned handle or null. The handle is
    // closed exactly once after one bounded wait. No process is modified.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(87) {
                return Ok(true);
            }
            return Err(format!(
                "could not wait for launcher process {pid} to exit: {error}"
            ));
        }
        let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
        let wait = WaitForSingleObject(handle, millis);
        CloseHandle(handle);
        if wait == WAIT_OBJECT_0 {
            Ok(true)
        } else if wait == WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(format!(
                "waiting for launcher process {pid} failed with wait result {wait}"
            ))
        }
    }
}

#[cfg(not(windows))]
fn wait_for_process_exit(_pid: u32, _timeout: Duration) -> Result<bool, String> {
    Err("the self-replacing launcher helper is supported on Windows only".to_owned())
}

fn retry_file_operation<T>(mut operation: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for delay_ms in RENAME_RETRY_DELAYS_MS {
        if let Ok(value) = operation() {
            return Ok(value);
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    operation()
}

fn restore_rollback(rollback: &Path, target: &Path) -> Result<(), String> {
    retry_file_operation(|| {
        #[cfg(windows)]
        {
            crate::file_ops::replace_file(rollback, target).map_err(|error| {
                format!("replace failed new executable with rollback copy: {error}")
            })
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(target);
            fs::rename(rollback, target).map_err(|error| format!("restore rollback copy: {error}"))
        }
    })
}

fn cleanup_incoming_copy(incoming: &Path, root: &Path) {
    if let Err(error) = fs::remove_file(incoming)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        append_updater_log(
            root,
            &format!(
                "Warning: could not remove incomplete cross-volume launcher copy {}: {error}",
                incoming.display()
            ),
        );
    }
}

fn install_staged(staged: &Path, target: &Path, root: &Path) -> Result<(), String> {
    match fs::rename(staged, target) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(17 | 18)) => {
            // The launcher root and installed executable can be on different
            // volumes. Copy beside the destination and rename on that volume.
            let incoming = incoming_path_for(target);
            let other_helpers = other_active_update_helper_count(root).map_err(|error| {
                format!("could not check for active update helpers before staging a swap: {error}")
            })?;
            ensure_incoming_available(&incoming, root, other_helpers != 0)?;
            if let Err(copy_error) = fs::copy(staged, &incoming) {
                cleanup_incoming_copy(&incoming, root);
                return Err(format!(
                    "copy staged executable across volumes: {copy_error}"
                ));
            }
            if let Err(rename_error) = fs::rename(&incoming, target) {
                cleanup_incoming_copy(&incoming, root);
                return Err(format!(
                    "commit cross-volume staged executable: {rename_error}"
                ));
            }
            if let Err(remove_error) = fs::remove_file(staged) {
                append_updater_log(
                    root,
                    &format!(
                        "Warning: installed cross-volume launcher successfully, but could not remove old staged copy {}: {remove_error}",
                        staged.display()
                    ),
                );
            }
            Ok(())
        }
        Err(error) => Err(format!("move staged executable into place: {error}")),
    }
}

enum HandshakeOutcome {
    Acknowledged,
    EarlyExit(String),
    TimedOut,
}

fn wait_for_handshake(
    child: &mut Child,
    token_path: &Path,
    expected_token: &str,
    timeout: Duration,
) -> HandshakeOutcome {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return HandshakeOutcome::EarlyExit(status.to_string()),
            Ok(None) => {}
            Err(error) => {
                return HandshakeOutcome::EarlyExit(format!("status unavailable: {error}"));
            }
        }
        if fs::read_to_string(token_path)
            .ok()
            .is_some_and(|value| value.trim() == expected_token)
        {
            return match child.try_wait() {
                Ok(None) => HandshakeOutcome::Acknowledged,
                Ok(Some(status)) => HandshakeOutcome::EarlyExit(status.to_string()),
                Err(error) => HandshakeOutcome::EarlyExit(format!("status unavailable: {error}")),
            };
        }
        if started.elapsed() >= timeout {
            return HandshakeOutcome::TimedOut;
        }
        std::thread::sleep(HANDSHAKE_POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
    }
}

fn write_rollback_notice(
    root: &Path,
    journal: &UpdateApplyJournal,
    journal_path: &Path,
    reason: &str,
    detail: &str,
) -> RollbackNotice {
    let log_path = update_log_path(root);
    let notice_path = rollback_notice_path(root);
    let target = PathBuf::from(&journal.target_executable);
    let message = format!(
        "The OpenWF-Launcher update to v{} failed and was automatically rolled back to the previous launcher. Reason: {detail}.",
        journal.failed_update_version
    );
    let notice = RollbackNotice {
        schema_version: ROLLBACK_NOTICE_SCHEMA_VERSION,
        failed_version: journal.failed_update_version.clone(),
        reason: reason.to_owned(),
        message: message.clone(),
        occurred_at: Utc::now().to_rfc3339(),
        target_executable: journal.target_executable.clone(),
        log_path: log_path.to_string_lossy().into_owned(),
        notice_path: notice_path.to_string_lossy().into_owned(),
        journal_path: journal_path.to_string_lossy().into_owned(),
        restored_previous: true,
    };
    if let Ok(mut bytes) = serde_json::to_vec_pretty(&notice) {
        bytes.push(b'\n');
        let _ = atomic_write(&notice_path, &bytes);
    }
    append_updater_log(
        root,
        &format!(
            "Launcher update to v{} failed ({reason}: {detail}); previous executable restored to {} and relaunched. Rollback notice: {}",
            journal.failed_update_version,
            target.display(),
            notice_path.display()
        ),
    );
    notice
}

fn write_pre_swap_rollback_notice(
    root: &Path,
    journal: &UpdateApplyJournal,
    journal_path: &Path,
    reason: &str,
    detail: &str,
) -> RollbackNotice {
    let log_path = update_log_path(root);
    let notice_path = rollback_notice_path(root);
    let target = PathBuf::from(&journal.target_executable);
    let message = format!(
        "The OpenWF-Launcher update to v{} failed before replacing the launcher, and the previous launcher was kept. Reason: {detail}.",
        journal.failed_update_version
    );
    let notice = RollbackNotice {
        schema_version: ROLLBACK_NOTICE_SCHEMA_VERSION,
        failed_version: journal.failed_update_version.clone(),
        reason: reason.to_owned(),
        message: message.clone(),
        occurred_at: Utc::now().to_rfc3339(),
        target_executable: journal.target_executable.clone(),
        log_path: log_path.to_string_lossy().into_owned(),
        notice_path: notice_path.to_string_lossy().into_owned(),
        journal_path: journal_path.to_string_lossy().into_owned(),
        restored_previous: true,
    };
    if let Ok(mut bytes) = serde_json::to_vec_pretty(&notice) {
        bytes.push(b'\n');
        let _ = atomic_write(&notice_path, &bytes);
    }
    append_updater_log(
        root,
        &format!(
            "Launcher update to v{} failed before swapping executables ({reason}: {detail}); original executable remains at {}. Rollback notice: {}",
            journal.failed_update_version,
            target.display(),
            notice_path.display()
        ),
    );
    notice
}

#[cfg(windows)]
fn show_error_message_box(title: &str, message: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    fn wide(value: &str) -> Vec<u16> {
        OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let title = wide(title);
    let message = wide(message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_error_message_box(title: &str, message: &str) {
    eprintln!("{title}: {message}");
}

/// Recover from a helper failure before the live executable was replaced:
/// record a normal rollback notice, relaunch the still-present original
/// launcher, and only fall back to a native error dialog if that relaunch fails.
#[allow(clippy::too_many_arguments)]
fn recover_pre_swap_failure(
    root: &Path,
    target: &Path,
    journal: &UpdateApplyJournal,
    journal_path: &Path,
    status: &str,
    reason: &str,
    detail: &str,
    exit_code: i32,
    policy: HelperPolicy,
) -> i32 {
    let mut updated = journal.clone();
    mark_journal_status(journal_path, &mut updated, status);
    if !regular_file(target) {
        let message = format!(
            "The OpenWF-Launcher update to v{} failed before replacing the launcher ({detail}), and the original launcher at {} is missing. Reinstall the launcher manually.",
            journal.failed_update_version,
            target.display()
        );
        append_updater_log(root, &message);
        if policy.show_error_message_box {
            show_error_message_box("OpenWF-Launcher update failed", &message);
        }
        return exit_code;
    }
    let notice = write_pre_swap_rollback_notice(root, journal, journal_path, reason, detail);
    let mut command = Command::new(target);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(_) => append_updater_log(
            root,
            &format!(
                "Relaunched original OpenWF-Launcher after pre-swap failure ({reason}): {}",
                target.display()
            ),
        ),
        Err(error) => {
            let message = format!(
                "{}\n\nThe original launcher at {} could not be relaunched automatically: {error}. Start it manually.",
                notice.message,
                target.display()
            );
            append_updater_log(root, &message);
            if policy.show_error_message_box {
                show_error_message_box("OpenWF-Launcher update failed", &message);
            }
        }
    }
    exit_code
}

struct RollbackContext<'a> {
    root: &'a Path,
    target: &'a Path,
    rollback: &'a Path,
    journal: &'a UpdateApplyJournal,
    journal_path: &'a Path,
}

impl RollbackContext<'_> {
    fn after_failed_start(&self, reason: &str, detail: &str, restored_previous: &mut bool) -> i32 {
        if !*restored_previous {
            if let Err(error) = restore_rollback(self.rollback, self.target) {
                append_updater_log(
                    self.root,
                    &format!(
                        "CRITICAL: launcher update to v{} failed ({reason}) and rollback rename failed: {error}. Rollback copy remains at {}",
                        self.journal.failed_update_version,
                        self.rollback.display()
                    ),
                );
                *restored_previous = true;
                return HELPER_EXIT_RESTORE_FAILED;
            }
            *restored_previous = true;
        }
        match sha256_file(self.target) {
            Ok(actual) if actual.eq_ignore_ascii_case(&self.journal.target_sha256) => {}
            Ok(actual) => {
                append_updater_log(
                    self.root,
                    &format!(
                        "CRITICAL: restored launcher SHA-256 {actual} does not match previous executable {}",
                        self.journal.target_sha256
                    ),
                );
                return HELPER_EXIT_RESTORE_FAILED;
            }
            Err(error) => {
                append_updater_log(
                    self.root,
                    &format!("CRITICAL: could not verify restored launcher bytes: {error}"),
                );
                return HELPER_EXIT_RESTORE_FAILED;
            }
        }
        let _ = write_rollback_notice(self.root, self.journal, self.journal_path, reason, detail);
        let mut updated = self.journal.clone();
        mark_journal_status(self.journal_path, &mut updated, "rolledBack");
        let mut command = Command::new(self.target);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.spawn() {
            Ok(_) => append_updater_log(
                self.root,
                &format!(
                    "Relaunched restored previous OpenWF-Launcher after rolling back v{}.",
                    self.journal.failed_update_version
                ),
            ),
            Err(error) => append_updater_log(
                self.root,
                &format!(
                    "Previous launcher was restored but could not be relaunched automatically: {error}"
                ),
            ),
        }
        0
    }
}

fn run_update_helper_from_journal(journal_path: &Path) -> i32 {
    run_update_helper_from_journal_with_policy(journal_path, HelperPolicy::production())
}

fn run_update_helper_from_journal_with_policy(journal_path: &Path, policy: HelperPolicy) -> i32 {
    let bytes = match fs::metadata(journal_path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_JOURNAL_BYTES => {
            fs::read(journal_path)
        }
        _ => return HELPER_EXIT_MALFORMED_JOURNAL,
    };
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(_) => return HELPER_EXIT_MALFORMED_JOURNAL,
    };
    let journal: UpdateApplyJournal = match serde_json::from_slice(&bytes) {
        Ok(journal) => journal,
        Err(_) => return HELPER_EXIT_MALFORMED_JOURNAL,
    };
    let (root, target, staged, handshake, rollback) = match validate_helper_paths(&journal, policy)
    {
        Ok(paths) => paths,
        Err(error) => {
            // Only log when the root itself is an existing absolute directory.
            let root = PathBuf::from(&journal.launcher_root);
            if root.is_absolute() && root.is_dir() {
                append_updater_log(
                    &root,
                    &format!("Update helper refused invalid journal: {error}"),
                );
            }
            return HELPER_EXIT_MALFORMED_JOURNAL;
        }
    };
    append_updater_log(
        &root,
        &format!(
            "Update helper started for v{}; waiting for launcher PID {} to exit.",
            journal.failed_update_version, journal.parent_pid
        ),
    );
    match wait_for_process_exit(journal.parent_pid, policy.parent_exit_timeout) {
        Ok(true) => {}
        Ok(false) => {
            let detail = format!(
                "the previous launcher process did not exit within {} ms",
                policy.parent_exit_timeout.as_millis()
            );
            append_updater_log(
                &root,
                &format!(
                    "Update helper stopped before touching any executable: launcher PID {} did not exit within {} ms.",
                    journal.parent_pid,
                    policy.parent_exit_timeout.as_millis()
                ),
            );
            return recover_pre_swap_failure(
                &root,
                &target,
                &journal,
                journal_path,
                "parentStillRunning",
                "parentStillRunning",
                &detail,
                HELPER_EXIT_PARENT_TIMEOUT,
                policy,
            );
        }
        Err(error) => {
            let detail = format!("could not wait for the previous launcher process: {error}");
            append_updater_log(
                &root,
                &format!("Update helper stopped before touching any executable: {error}"),
            );
            return recover_pre_swap_failure(
                &root,
                &target,
                &journal,
                journal_path,
                "parentStillRunning",
                "parentStillRunning",
                &detail,
                HELPER_EXIT_PARENT_TIMEOUT,
                policy,
            );
        }
    }
    if let Err(error) = (|| -> Result<(), String> {
        let target_actual = sha256_file(&target)?;
        if !target_actual.eq_ignore_ascii_case(&journal.target_sha256) {
            return Err(
                "target executable changed after the update journal was written".to_owned(),
            );
        }
        let staged_metadata =
            fs::metadata(&staged).map_err(|error| format!("inspect staged executable: {error}"))?;
        if staged_metadata.len() != journal.staged_size_bytes {
            return Err("staged executable size changed after journal creation".to_owned());
        }
        let staged_actual = sha256_file(&staged)?;
        if !staged_actual.eq_ignore_ascii_case(&journal.staged_sha256) {
            return Err("staged executable SHA-256 changed after journal creation".to_owned());
        }
        Ok(())
    })() {
        append_updater_log(
            &root,
            &format!("Update helper stopped before swapping any executable: {error}"),
        );
        return recover_pre_swap_failure(
            &root,
            &target,
            &journal,
            journal_path,
            "payloadRejected",
            "payloadRejected",
            &error,
            HELPER_EXIT_SWAP_FAILED,
            policy,
        );
    }
    if let Err(error) = retry_file_operation(|| {
        fs::rename(&target, &rollback).map_err(|rename_error| rename_error.to_string())
    }) {
        append_updater_log(
            &root,
            &format!(
                "Update helper could not preserve the current executable as {}: {error}",
                rollback.display()
            ),
        );
        let detail = format!(
            "could not preserve the current executable as {}: {error}",
            rollback.display()
        );
        return recover_pre_swap_failure(
            &root,
            &target,
            &journal,
            journal_path,
            "backupFailed",
            "backupFailed",
            &detail,
            HELPER_EXIT_SWAP_FAILED,
            policy,
        );
    }
    let mut restored_previous = false;
    let rollback_context = RollbackContext {
        root: &root,
        target: &target,
        rollback: &rollback,
        journal: &journal,
        journal_path,
    };
    if let Err(error) = install_staged(&staged, &target, &root) {
        let detail = format!("could not move the verified staged launcher into place: {error}");
        return rollback_context.after_failed_start("swap_failed", &detail, &mut restored_previous);
    }
    append_updater_log(
        &root,
        &format!(
            "Update helper moved v{} executable into place; launch health handshake started.",
            journal.failed_update_version
        ),
    );
    let mut command = Command::new(&target);
    command
        .arg(UPDATE_HANDSHAKE_ARG)
        .arg(&handshake)
        .env(HANDSHAKE_TOKEN_ENV, &journal.handshake_token);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let detail = format!("the new launcher process could not be started: {error}");
            return rollback_context.after_failed_start(
                "launch_failed",
                &detail,
                &mut restored_previous,
            );
        }
    };
    match wait_for_handshake(
        &mut child,
        &handshake,
        &journal.handshake_token,
        HANDSHAKE_TIMEOUT,
    ) {
        HandshakeOutcome::Acknowledged => {
            append_updater_log(
                &root,
                &format!(
                    "Launcher update to v{} acknowledged normal startup; keeping the new executable.",
                    journal.failed_update_version
                ),
            );
            let mut updated = journal.clone();
            mark_journal_status(journal_path, &mut updated, "succeeded");
            // A successful retry supersedes an older failed-update banner.
            // The append-only runtime log retains the full failure history.
            let _ = fs::remove_file(rollback_notice_path(&root));
            match fs::remove_file(&rollback) {
                Ok(()) => append_updater_log(
                    &root,
                    &format!(
                        "Removed successful update rollback copy {}.",
                        rollback.display()
                    ),
                ),
                Err(error) => append_updater_log(
                    &root,
                    &format!(
                        "Launcher update succeeded and is marked succeeded in the journal, but the rollback copy {} could not be removed: {error}",
                        rollback.display()
                    ),
                ),
            }
            let _ = fs::remove_file(&handshake);
            0
        }
        HandshakeOutcome::EarlyExit(detail) => {
            let detail = format!("the new launcher exited before acknowledging startup ({detail})");
            rollback_context.after_failed_start("early_exit", &detail, &mut restored_previous)
        }
        HandshakeOutcome::TimedOut => {
            let _ = child.kill();
            let _ = child.wait();
            let detail = format!(
                "the new launcher did not acknowledge startup within {} seconds",
                HANDSHAKE_TIMEOUT.as_secs()
            );
            rollback_context.after_failed_start(
                "handshake_timeout",
                &detail,
                &mut restored_previous,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write as IoWrite};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::{self, JoinHandle};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ed25519_dalek::{Signer, SigningKey};
    use openwf_core::updates::{
        ReleaseAsset, ReleaseManifest, TrustedUpdateKey, TrustedUpdateKeyStatus,
    };
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    const KEY_ID: &str = "test-offline-release-key";

    fn signing_key() -> SigningKey {
        // Test-only deterministic key material. No production or offline key
        // is generated, stored, or read by these tests.
        SigningKey::from_bytes(&[13_u8; 32])
    }

    fn trusted_keys() -> TrustedUpdateKeys {
        TrustedUpdateKeys {
            keys: vec![TrustedUpdateKey {
                key_id: KEY_ID.to_owned(),
                public_key_base64: STANDARD.encode(signing_key().verifying_key().to_bytes()),
                status: TrustedUpdateKeyStatus::Active,
            }],
        }
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn manifest_for(
        version: &str,
        asset_name: &str,
        asset_url: &str,
        bytes: &[u8],
    ) -> ReleaseManifest {
        ReleaseManifest {
            schema_version: 1,
            product: "openwf-launcher".to_owned(),
            channel: "stable".to_owned(),
            version: version.to_owned(),
            published_at: "2026-12-22T15:30:00Z".to_owned(),
            release_notes:
                "Stable channel release.\n- Verifies signed manifests\n- Rolls back failed startup"
                    .to_owned(),
            min_windows_version: Some("10.0.17763".to_owned()),
            asset: ReleaseAsset {
                platform: "windows-x64".to_owned(),
                file_name: asset_name.to_owned(),
                url: asset_url.to_owned(),
                size_bytes: bytes.len() as u64,
                sha256: digest(bytes),
            },
        }
    }

    fn envelope_for(manifest: &ReleaseManifest) -> SignedReleaseEnvelope {
        let manifest_json = serde_json::to_string_pretty(manifest).unwrap();
        let signature = signing_key().sign(manifest_json.as_bytes());
        SignedReleaseEnvelope {
            schema_version: 1,
            key_id: KEY_ID.to_owned(),
            signature_base64: STANDARD.encode(signature.to_bytes()),
            manifest_json,
        }
    }

    fn envelope_json(manifest: &ReleaseManifest) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(&envelope_for(manifest)).unwrap();
        bytes.push(b'\n');
        bytes
    }

    struct TestResponse {
        status: u16,
        body: Vec<u8>,
        delay: Duration,
    }

    impl TestResponse {
        fn ok(body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                body: b"test response".to_vec(),
                delay: Duration::ZERO,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn serve_responses(responses: Vec<TestResponse>) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback test server");
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let handle = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept loopback request");
                let _request = read_http_request(&mut stream);
                counter.fetch_add(1, Ordering::SeqCst);
                if !response.delay.is_zero() {
                    thread::sleep(response.delay);
                }
                let head = format!(
                    "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    response.status,
                    response.body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&response.body);
                let _ = stream.flush();
            }
        });
        (format!("http://{address}"), requests, handle)
    }

    #[tokio::test]
    async fn loopback_manifest_fetch_verifies_signature_and_surfaces_offer() {
        let root = tempdir().unwrap();
        let asset_bytes = b"MZ synthetic launcher bytes";
        let manifest = manifest_for(
            "0.2.0",
            "OpenWF-Launcher.exe",
            "http://127.0.0.1:9/OpenWF-Launcher.exe",
            asset_bytes,
        );
        let envelope = envelope_json(&manifest);
        let (base, requests, server) = serve_responses(vec![TestResponse::ok(envelope.clone())]);
        let manifest_url = format!("{base}/openwf-launcher-release.json");
        let updater = LauncherUpdater::new();
        let status = updater
            .check(root.path(), &manifest_url, "0.1.0", &trusted_keys())
            .await;
        assert_eq!(status.state, LauncherUpdateState::UpdateAvailable);
        assert_eq!(status.current_version, "0.1.0");
        assert_eq!(status.channel, "stable");
        assert!(!status.staged_ready);
        assert!(status.last_rollback_notice.is_none());
        let offer = status.offer.clone().expect("verified offer");
        assert_eq!(offer.version, "0.2.0");
        assert_eq!(offer.asset_name, "OpenWF-Launcher.exe");
        assert_eq!(offer.size_bytes, asset_bytes.len() as u64);
        assert!(offer.release_notes.contains("signed manifests"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.join().unwrap();

        let serialized = serde_json::to_value(&status).unwrap();
        assert_eq!(serialized["state"], "updateAvailable");
        assert!(serialized.get("lastRollbackNotice").is_some());

        let mut tampered = envelope.clone();
        let mut value: Value = serde_json::from_slice(&tampered).unwrap();
        value["signatureBase64"] = Value::String(STANDARD.encode([1_u8; 64]));
        tampered = serde_json::to_vec(&value).unwrap();
        let (base, requests, server) = serve_responses(vec![TestResponse::ok(tampered)]);
        let status = updater
            .check(
                root.path(),
                &format!("{base}/openwf-launcher-release.json"),
                "0.1.0",
                &trusted_keys(),
            )
            .await;
        assert_eq!(status.state, LauncherUpdateState::VerificationFailed);
        assert!(status.offer.is_none());
        assert!(status.message.contains("signature_invalid"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn offline_not_found_and_rate_limit_are_nonfatal_structured_states() {
        let root = tempdir().unwrap();
        let keys = trusted_keys();
        let updater = LauncherUpdater::new();

        let closed_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let closed_address = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let status = updater
            .check(
                root.path(),
                &format!("http://{closed_address}/openwf-launcher-release.json"),
                "0.1.0",
                &keys,
            )
            .await;
        assert_eq!(status.state, LauncherUpdateState::Offline);
        assert!(status.offer.is_none());
        assert!(status.message.contains("remain playable"));

        for (http_status, expected, fragment) in [
            (404_u16, LauncherUpdateState::Error, "HTTP 404"),
            (429, LauncherUpdateState::Offline, "rate-limiting"),
            (503, LauncherUpdateState::Offline, "temporarily unavailable"),
        ] {
            let (base, requests, server) = serve_responses(vec![TestResponse::status(http_status)]);
            let status = updater
                .check(
                    root.path(),
                    &format!("{base}/openwf-launcher-release.json"),
                    "0.1.0",
                    &keys,
                )
                .await;
            assert_eq!(
                status.state, expected,
                "HTTP {http_status}: {}",
                status.message
            );
            assert!(status.offer.is_none());
            assert!(status.message.contains(fragment), "{}", status.message);
            assert_eq!(requests.load(Ordering::SeqCst), 1);
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn empty_keyset_fails_closed_while_embedded_keyset_has_active_key() {
        let root = tempdir().unwrap();
        let updater = LauncherUpdater::new();
        let empty_keyset = TrustedUpdateKeys::parse(r#"{"keys":[]}"#).unwrap();
        let status = updater
            .check(
                root.path(),
                "http://127.0.0.1:9/never-requested.json",
                "0.1.0",
                &empty_keyset,
            )
            .await;
        assert_eq!(status.state, LauncherUpdateState::UnconfiguredKeys);
        assert!(status.offer.is_none());
        assert!(!status.staged_ready);
        assert!(status.message.contains("no_signing_keys_configured"));

        let embedded = load_trusted_update_keys().expect("embedded update keyset must parse");
        assert!(
            embedded
                .keys
                .iter()
                .any(|key| key.status == TrustedUpdateKeyStatus::Active),
            "embedded update keyset must include an active Ed25519 key"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_checks_share_the_single_in_flight_request() {
        let root = tempdir().unwrap();
        let asset_bytes = b"MZ delayed manifest response";
        let manifest = manifest_for(
            "0.2.0",
            "OpenWF-Launcher.exe",
            "http://127.0.0.1:9/OpenWF-Launcher.exe",
            asset_bytes,
        );
        let (base, requests, server) = serve_responses(vec![
            TestResponse::ok(envelope_json(&manifest)).delayed(Duration::from_millis(250)),
        ]);
        let url = format!("{base}/openwf-launcher-release.json");
        let updater = LauncherUpdater::new();
        let keys = trusted_keys();
        let (first, second) = tokio::join!(
            updater.check(root.path(), &url, "0.1.0", &keys),
            updater.check(root.path(), &url, "0.1.0", &keys),
        );
        assert_eq!(first, second);
        assert_eq!(first.state, LauncherUpdateState::UpdateAvailable);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "two concurrent callers must share one network request"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn loopback_consented_download_verifies_size_and_sha256_before_ready() {
        let root = tempdir().unwrap();
        let asset_bytes = b"MZ complete synthetic launcher update payload";
        // Serve the real two-request sequence: manifest, then asset.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let asset_url = format!("http://{address}/OpenWF-Launcher.exe");
        let manifest = manifest_for("0.2.0", "OpenWF-Launcher.exe", &asset_url, asset_bytes);
        let manifest_response = envelope_json(&manifest);
        let asset_response = asset_bytes.to_vec();
        let server = thread::spawn(move || {
            for response in [
                TestResponse::ok(manifest_response),
                TestResponse::ok(asset_response),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let _request = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&response.body).unwrap();
                stream.flush().unwrap();
            }
        });
        let manifest_url = format!("http://{address}/openwf-launcher-release.json");
        let updater = LauncherUpdater::new();
        let keys = trusted_keys();
        let status = updater
            .check(root.path(), &manifest_url, "0.1.0", &keys)
            .await;
        assert_eq!(status.state, LauncherUpdateState::UpdateAvailable);
        let pending = updater.pending_offer().expect("verified offer");
        let jobs = JobManager::new();
        let job = jobs.create(UPDATE_JOB_KIND, "0.2.0");
        let receipt = download_launcher_update_worker(root.path(), &pending, "0.1.0", &job)
            .await
            .expect("verified download");
        assert!(receipt.ready);
        assert_eq!(receipt.version, "0.2.0");
        assert_eq!(receipt.size_bytes, asset_bytes.len() as u64);
        assert_eq!(receipt.sha256, digest(asset_bytes));
        assert_eq!(
            std::fs::read(&receipt.executable_path).unwrap(),
            asset_bytes
        );
        assert!(Path::new(&receipt.manifest_path).is_file());
        assert_eq!(
            std::fs::metadata(&receipt.executable_path).unwrap().len(),
            asset_bytes.len() as u64
        );
        assert!(verify_staged_payload(root.path(), &pending, "0.1.0").is_ok());
        assert_eq!(job.view().percent, Some(100.0));
        server.join().unwrap();

        // The ready state is derived from reverification, never a marker. A
        // changed staged signature or one extra payload byte invalidates it.
        let envelope_path = root
            .path()
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join(STAGED_ENVELOPE_FILE);
        let original_envelope = std::fs::read(&envelope_path).unwrap();
        let mut value: Value = serde_json::from_slice(&original_envelope).unwrap();
        value["signatureBase64"] = Value::String(STANDARD.encode([2_u8; 64]));
        std::fs::write(&envelope_path, serde_json::to_vec(&value).unwrap()).unwrap();
        let signature_error = verify_staged_payload(root.path(), &pending, "0.1.0")
            .err()
            .expect("tampered staged signature must fail");
        assert_eq!(signature_error.code, "launcher_update_staged_invalid");
        std::fs::write(&envelope_path, &original_envelope).unwrap();
        let mut tampered_payload = asset_bytes.to_vec();
        tampered_payload.push(0x7f);
        std::fs::write(&receipt.executable_path, &tampered_payload).unwrap();
        let size_error = verify_staged_payload(root.path(), &pending, "0.1.0")
            .err()
            .expect("changed staged payload size must fail");
        assert_eq!(size_error.code, "launcher_update_staged_invalid");
    }

    #[tokio::test]
    async fn loopback_download_digest_mismatch_is_rejected_and_not_ready() {
        let root = tempdir().unwrap();
        let declared_bytes = b"MZ expected content";
        let served_bytes = b"MZ tampered content";
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let manifest = manifest_for(
            "0.2.0",
            "OpenWF-Launcher.exe",
            &format!("http://{address}/OpenWF-Launcher.exe"),
            declared_bytes,
        );
        let manifest_response = envelope_json(&manifest);
        let server = thread::spawn(move || {
            for response in [
                TestResponse::ok(manifest_response),
                TestResponse::ok(served_bytes.to_vec()),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let _request = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&response.body).unwrap();
                stream.flush().unwrap();
            }
        });
        let updater = LauncherUpdater::new();
        let keys = trusted_keys();
        let status = updater
            .check(
                root.path(),
                &format!("http://{address}/openwf-launcher-release.json"),
                "0.1.0",
                &keys,
            )
            .await;
        assert_eq!(status.state, LauncherUpdateState::UpdateAvailable);
        let pending = updater.pending_offer().unwrap();
        let jobs = JobManager::new();
        let job = jobs.create(UPDATE_JOB_KIND, "0.2.0");
        let error = download_launcher_update_worker(root.path(), &pending, "0.1.0", &job)
            .await
            .expect_err("served bytes do not match the signed digest");
        assert_eq!(error.code, "launcher_update_download_failed");
        assert!(
            error.message.contains("SHA-256 mismatch") || error.message.contains("digest"),
            "{}",
            error.message
        );
        let error = verify_staged_payload(root.path(), &pending, "0.1.0")
            .err()
            .expect("mismatched payload cannot be staged ready");
        assert_eq!(error.code, "launcher_update_staged_invalid");
        server.join().unwrap();
    }

    #[test]
    fn active_job_or_game_session_refuses_update_download_and_apply() {
        assert!(ensure_launcher_update_not_blocked(false, false).is_ok());
        let jobs = JobManager::new();
        let active = jobs.create("install", "44.0.0");
        let error = ensure_launcher_update_not_blocked(jobs.has_active(), false).unwrap_err();
        assert_eq!(error.code, "launcher_update_jobs_active");
        assert!(active.view().status == "running");
        let error = ensure_launcher_update_not_blocked(false, true).unwrap_err();
        assert_eq!(error.code, "launcher_update_session_active");
        assert!(error.message.contains("game session"));
    }

    #[test]
    fn manifest_channel_override_is_https_or_debug_loopback_only() {
        assert!(validate_manifest_channel_url(DEFAULT_MANIFEST_URL).is_ok());
        assert!(validate_manifest_channel_url("https://updates.example/openwf.json").is_ok());
        assert!(validate_manifest_channel_url("http://127.0.0.1:8080/openwf.json").is_ok());
        for invalid in [
            "http://github.com/andomort/OpenWF-Launcher/releases/latest/download/a.json",
            "http://localhost:8080/openwf.json",
            "ftp://example.com/openwf.json",
            "https://user:pass@example.com/openwf.json",
            "https://example.com/openwf.json#fragment",
        ] {
            assert!(
                validate_manifest_channel_url(invalid).is_err(),
                "{invalid:?} must be refused"
            );
        }
    }

    #[test]
    fn handshake_acknowledgment_is_atomic_and_requires_a_valid_absolute_token() {
        let root = tempdir().unwrap();
        let path = root.path().join("handshake.token");
        let token = "ab".repeat(32);
        acknowledge_update_handshake(&path, &token).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
        assert!(!root.path().join("handshake.token.openwf-writing").exists());
        assert!(acknowledge_update_handshake(Path::new("relative.token"), &token).is_err());
        assert!(acknowledge_update_handshake(&path, "short").is_err());
        assert!(acknowledge_update_handshake(&path, &"z".repeat(64)).is_err());
    }

    fn write_cmd(path: &Path, lines: &[&str]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = format!("{}\r\n", lines.join("\r\n"));
        std::fs::write(path, text).unwrap();
    }

    fn protected_fixture(root: &Path) {
        for (relative, bytes) in [
            (
                "Games/game-1/Warframe.x64.exe",
                b"fake game executable".as_slice(),
            ),
            ("Games/game-1/cache.bin", &[0_u8, 1, 2, 255, 254, 8, 9]),
            (
                "OpenWF-Core/ServerData/config.json",
                b"{\"httpPort\":80,\"player\":\"preserve me\"}".as_slice(),
            ),
            ("OpenWF-Core/ServerData/db/account.bin", &[77_u8; 257]),
            ("backups/save.bin", b"player backup bytes".as_slice()),
            (
                "Launcher/runtime/node/node.exe",
                b"fake runtime bytes".as_slice(),
            ),
            (
                "Launcher/state/preferences.json",
                b"{\"schemaVersion\":1,\"keep\":true}".as_slice(),
            ),
            (
                "Launcher/cache/patches/existing.patch",
                b"cached patch bytes".as_slice(),
            ),
            (
                "Launcher/logs/user-existing.log",
                b"existing user log bytes".as_slice(),
            ),
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    fn protected_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        [
            "Games/game-1/Warframe.x64.exe",
            "Games/game-1/cache.bin",
            "OpenWF-Core/ServerData/config.json",
            "OpenWF-Core/ServerData/db/account.bin",
            "backups/save.bin",
            "Launcher/runtime/node/node.exe",
            "Launcher/state/preferences.json",
            "Launcher/cache/patches/existing.patch",
            "Launcher/logs/user-existing.log",
        ]
        .into_iter()
        .map(|relative| {
            (
                relative.to_owned(),
                std::fs::read(root.join(relative)).unwrap(),
            )
        })
        .collect()
    }

    fn spawn_exiting_parent() -> Child {
        Command::new("cmd")
            .args(["/C", "ping -n 2 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start short-lived synthetic parent")
    }

    fn write_script_journal(
        root: &Path,
        target: &Path,
        staged: &Path,
        parent_pid: u32,
    ) -> (PathBuf, PathBuf, UpdateApplyJournal) {
        let handshake = root
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join("handshake.token");
        let journal_path = root
            .join("Launcher/cache")
            .join("updates")
            .join("apply-test.json");
        let journal = UpdateApplyJournal {
            schema_version: 1,
            status: "pending".to_owned(),
            parent_pid,
            target_executable: target.to_string_lossy().into_owned(),
            staged_executable: staged.to_string_lossy().into_owned(),
            staged_size_bytes: std::fs::metadata(staged).unwrap().len(),
            staged_sha256: sha256_file(staged).unwrap(),
            target_sha256: sha256_file(target).unwrap(),
            failed_update_version: "0.2.0".to_owned(),
            handshake_path: handshake.to_string_lossy().into_owned(),
            handshake_token: "cd".repeat(32),
            launcher_root: root.to_string_lossy().into_owned(),
            created_at: "2026-12-22T15:30:00Z".to_owned(),
        };
        let mut bytes = serde_json::to_vec_pretty(&journal).unwrap();
        bytes.push(b'\n');
        std::fs::write(&journal_path, bytes).unwrap();
        (journal_path, handshake, journal)
    }

    #[test]
    fn real_helper_swaps_acknowledged_launcher_cleans_rollback_and_preserves_user_data() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        protected_fixture(root);
        let before = protected_snapshot(root);
        let target = root.join("OpenWF-Launcher.cmd");
        let staged = root
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join("OpenWF-Launcher-new.cmd");
        write_cmd(&target, &["@echo off", "exit /b 91"]);
        write_cmd(
            &staged,
            &[
                "@echo off",
                "if not \"%~1\"==\"--openwf-update-handshake\" exit /b 92",
                ">\"%~2\" echo %OPENWF_UPDATE_HANDSHAKE_TOKEN%",
                "ping -n 2 127.0.0.1 >nul",
                "exit /b 0",
            ],
        );
        let new_bytes = std::fs::read(&staged).unwrap();
        let mut parent = spawn_exiting_parent();
        let (journal_path, _handshake, _journal) =
            write_script_journal(root, &target, &staged, parent.id());
        let code = run_update_helper_from_journal_with_policy(
            &journal_path,
            HelperPolicy {
                allow_scripts: true,
                ..HelperPolicy::production()
            },
        );
        assert_eq!(code, 0);
        let _ = parent.wait();
        assert_eq!(std::fs::read(&target).unwrap(), new_bytes);
        assert!(
            !rollback_path_for(&target).exists(),
            "successful rollback copy removed"
        );
        assert!(read_last_rollback_notice(root).is_none());
        let journal: UpdateApplyJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.status, "succeeded");
        assert!(update_log_path(root).is_file());
        assert_eq!(protected_snapshot(root), before);
        // The synthetic acknowledged launcher intentionally stays alive for a
        // moment so the helper can observe it; let it finish before tempdir drops.
        thread::sleep(Duration::from_millis(1400));
    }

    #[test]
    fn real_helper_rolls_back_early_exit_restores_original_relaunches_and_preserves_user_data() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        protected_fixture(root);
        let before = protected_snapshot(root);
        let marker = root.join("old-launcher-relaunched.marker");
        let target = root.join("OpenWF-Launcher.cmd");
        let original_text = format!(
            "@echo off\r\nif \"%~1\"==\"--openwf-update-handshake\" exit /b 90\r\n>\"{}\" echo restored previous launcher\r\nexit /b 0\r\n",
            marker.display()
        );
        std::fs::write(&target, original_text.as_bytes()).unwrap();
        let original_bytes = std::fs::read(&target).unwrap();
        let staged = root
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join("OpenWF-Launcher-new.cmd");
        write_cmd(
            &staged,
            &[
                "@echo off",
                "if \"%~1\"==\"--openwf-update-handshake\" exit /b 7",
                "exit /b 8",
            ],
        );
        let mut parent = spawn_exiting_parent();
        let (journal_path, _handshake, _journal) =
            write_script_journal(root, &target, &staged, parent.id());
        let code = run_update_helper_from_journal_with_policy(
            &journal_path,
            HelperPolicy {
                allow_scripts: true,
                ..HelperPolicy::production()
            },
        );
        assert_eq!(code, 0);
        let _ = parent.wait();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            original_bytes,
            "original executable bytes must be restored"
        );
        assert!(!rollback_path_for(&target).exists());
        assert_eq!(
            protected_snapshot(root),
            before,
            "instances, server-data, backups, runtime, preferences, existing Launcher/cache/log files stay byte-identical"
        );
        let notice = read_last_rollback_notice(root).expect("structured rollback notice");
        assert_eq!(notice.failed_version, "0.2.0");
        assert_eq!(notice.reason, "early_exit");
        assert!(notice.restored_previous);
        assert!(notice.message.contains("automatically rolled back"));
        assert!(Path::new(&notice.log_path).is_file());
        assert!(Path::new(&notice.notice_path).is_file());
        assert_eq!(notice.journal_path, journal_path.to_string_lossy());
        let log_text = std::fs::read_to_string(update_log_path(root)).unwrap();
        assert!(log_text.contains("previous executable restored"));
        let journal: UpdateApplyJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.status, "rolledBack");
        let deadline = Instant::now() + Duration::from_secs(4);
        while !marker.is_file() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            marker.is_file(),
            "the restored previous executable must be relaunched automatically"
        );
    }

    #[test]
    fn apply_reentry_guard_rejects_a_second_apply_until_failure_or_process_exit() {
        let updater = LauncherUpdater::new();
        let first = updater.begin_apply().expect("first apply reservation");
        assert!(
            updater.begin_apply().is_none(),
            "double-click must be rejected while apply preparation is in progress"
        );
        drop(first);
        let mut completed = updater
            .begin_apply()
            .expect("guard releases after a failure");
        completed.keep_until_process_exit();
        drop(completed);
        assert!(
            updater.begin_apply().is_none(),
            "a successful apply keeps the guard latched while Tauri exits"
        );
    }

    #[test]
    fn startup_pruning_removes_only_stale_apply_helper_executables() {
        let root = tempdir().unwrap();
        let updates = root.path().join("Launcher/cache").join("updates");
        std::fs::create_dir_all(&updates).unwrap();
        let stale = updates.join("apply-20261222T153000.000Z.helper.exe");
        let journal = updates.join("apply-20261222T153000.000Z.json");
        let unrelated = updates.join("release.helper.exe");
        for path in [&stale, &journal, &unrelated] {
            std::fs::write(path, b"synthetic").unwrap();
        }
        prune_stale_update_helpers(root.path());
        assert!(!stale.exists(), "stale helper executable is pruned");
        assert!(journal.is_file(), "apply journals are not deleted");
        assert!(
            unrelated.is_file(),
            "only apply-*.helper.exe files are pruned"
        );
    }

    fn wait_for_marker(path: &Path) -> bool {
        for _ in 0..100 {
            if path.is_file() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn payload_rejection_writes_a_notice_and_relaunches_the_original_launcher() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.cmd");
        let marker = root.join("relaunched.txt");
        write_cmd(
            &target,
            &[
                "@echo off",
                &format!(">\"{}\" echo relaunched", marker.display()),
                "exit /b 0",
            ],
        );
        let original = std::fs::read(&target).unwrap();
        let staged = root
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join("OpenWF-Launcher-new.cmd");
        write_cmd(&staged, &["@echo off", "exit /b 93"]);
        let mut parent = spawn_exiting_parent();
        let (journal_path, _handshake, _journal) =
            write_script_journal(root, &target, &staged, parent.id());
        std::fs::write(&staged, b"tampered after the journal was written").unwrap();
        let code = run_update_helper_from_journal_with_policy(
            &journal_path,
            HelperPolicy {
                allow_scripts: true,
                show_error_message_box: false,
                ..HelperPolicy::production()
            },
        );
        let _ = parent.wait();
        assert_eq!(code, HELPER_EXIT_SWAP_FAILED);
        let journal: UpdateApplyJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.status, "payloadRejected");
        let notice = read_last_rollback_notice(root).expect("pre-swap rollback notice");
        assert_eq!(notice.reason, "payloadRejected");
        assert_eq!(notice.journal_path, journal_path.to_string_lossy());
        assert!(notice.restored_previous);
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(
            wait_for_marker(&marker),
            "the original launcher must be relaunched after a pre-swap failure"
        );
    }

    #[test]
    fn parent_timeout_writes_a_notice_and_relaunches_the_original_launcher() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.cmd");
        let marker = root.join("relaunched.txt");
        write_cmd(
            &target,
            &[
                "@echo off",
                &format!(">\"{}\" echo relaunched", marker.display()),
                "exit /b 0",
            ],
        );
        let staged = root
            .join("Launcher/cache")
            .join("updates")
            .join("0.2.0")
            .join("OpenWF-Launcher-new.cmd");
        write_cmd(&staged, &["@echo off", "exit /b 0"]);
        let (journal_path, _handshake, _journal) =
            write_script_journal(root, &target, &staged, std::process::id());
        let code = run_update_helper_from_journal_with_policy(
            &journal_path,
            HelperPolicy {
                allow_scripts: true,
                parent_exit_timeout: Duration::from_millis(120),
                show_error_message_box: false,
            },
        );
        assert_eq!(code, HELPER_EXIT_PARENT_TIMEOUT);
        let journal: UpdateApplyJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.status, "parentStillRunning");
        let notice = read_last_rollback_notice(root).expect("parent timeout notice");
        assert_eq!(notice.reason, "parentStillRunning");
        assert!(
            wait_for_marker(&marker),
            "the original launcher must be relaunched after the parent timeout"
        );
    }

    #[test]
    fn backup_failed_recovery_records_the_notice_even_when_relaunch_fails() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.exe");
        std::fs::write(&target, b"not a runnable Windows executable").unwrap();
        let staged = root.join("staged.exe");
        write_cmd(&staged, &["@echo off", "exit /b 0"]);
        std::fs::create_dir_all(root.join("Launcher/cache").join("updates")).unwrap();
        let (journal_path, _handshake, journal) =
            write_script_journal(root, &target, &staged, std::process::id());
        let code = recover_pre_swap_failure(
            root,
            &target,
            &journal,
            &journal_path,
            "backupFailed",
            "backupFailed",
            "could not preserve the current executable",
            HELPER_EXIT_SWAP_FAILED,
            HelperPolicy {
                allow_scripts: true,
                show_error_message_box: false,
                ..HelperPolicy::production()
            },
        );
        assert_eq!(code, HELPER_EXIT_SWAP_FAILED);
        let journal: UpdateApplyJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal.status, "backupFailed");
        let notice = read_last_rollback_notice(root).expect("backup failure notice");
        assert_eq!(notice.reason, "backupFailed");
        assert!(target.is_file(), "the original executable remains present");
        let log = std::fs::read_to_string(update_log_path(root)).unwrap();
        assert!(log.contains("could not be relaunched automatically"));
    }

    #[test]
    fn startup_pruning_removes_succeeded_rollback_and_stale_incoming_files() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let updates = root.join("Launcher/cache").join("updates");
        std::fs::create_dir_all(&updates).unwrap();
        let target = root.join("OpenWF-Launcher.exe");
        std::fs::write(&target, b"current launcher").unwrap();
        let rollback = rollback_path_for(&target);
        let incoming = incoming_path_for(&target);
        std::fs::write(&rollback, b"old launcher").unwrap();
        std::fs::write(&incoming, b"stale incoming copy").unwrap();

        let other = root.join("Other-Launcher.exe");
        std::fs::write(&other, b"other launcher").unwrap();
        let other_rollback = rollback_path_for(&other);
        let other_incoming = incoming_path_for(&other);
        std::fs::write(&other_rollback, b"other rollback").unwrap();
        std::fs::write(&other_incoming, b"other stale incoming").unwrap();

        let make_journal = |status: &str, target: &Path| UpdateApplyJournal {
            schema_version: 1,
            status: status.to_owned(),
            parent_pid: 42,
            target_executable: target.to_string_lossy().into_owned(),
            staged_executable: root.join("staged.exe").to_string_lossy().into_owned(),
            staged_size_bytes: 1,
            staged_sha256: "a".repeat(64),
            target_sha256: "b".repeat(64),
            failed_update_version: "0.2.0".to_owned(),
            handshake_path: root.join("handshake").to_string_lossy().into_owned(),
            handshake_token: "cd".repeat(32),
            launcher_root: root.to_string_lossy().into_owned(),
            created_at: "2026-12-22T15:30:00Z".to_owned(),
        };
        for (name, journal) in [
            ("apply-success.json", make_journal("succeeded", &target)),
            ("apply-failed.json", make_journal("rolledBack", &other)),
        ] {
            std::fs::write(
                updates.join(name),
                serde_json::to_vec_pretty(&journal).unwrap(),
            )
            .unwrap();
        }
        prune_stale_update_helpers(root);
        assert!(
            !rollback.exists(),
            "a succeeded journal's leftover rollback copy is pruned"
        );
        assert!(
            other_rollback.is_file(),
            "non-succeeded rollback copies are kept for recovery"
        );
        assert!(!incoming.exists(), "stale incoming copy is removed");
        assert!(!other_incoming.exists(), "stale incoming copy is removed");
        assert!(updates.join("apply-success.json").is_file());
        assert!(updates.join("apply-failed.json").is_file());
    }

    fn write_prune_journal(root: &Path, name: &str, status: &str, target: &Path, created_at: &str) {
        let updates = root.join("Launcher/cache").join("updates");
        std::fs::create_dir_all(&updates).unwrap();
        let journal = UpdateApplyJournal {
            schema_version: 1,
            status: status.to_owned(),
            parent_pid: 42,
            target_executable: target.to_string_lossy().into_owned(),
            staged_executable: root.join("staged.exe").to_string_lossy().into_owned(),
            staged_size_bytes: 1,
            staged_sha256: "a".repeat(64),
            target_sha256: "b".repeat(64),
            failed_update_version: "0.2.0".to_owned(),
            handshake_path: root.join("handshake").to_string_lossy().into_owned(),
            handshake_token: "cd".repeat(32),
            launcher_root: root.to_string_lossy().into_owned(),
            created_at: created_at.to_owned(),
        };
        std::fs::write(
            updates.join(name),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn startup_pruning_keeps_rollback_when_newest_journal_is_not_succeeded() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        for (name, status, newer_at) in [
            ("failed", "rolledBack", "2026-12-22T15:30:00Z"),
            ("pending", "pending", "2026-12-22T15:45:00Z"),
        ] {
            let target = root.join(format!("OpenWF-Launcher-{name}.exe"));
            std::fs::write(&target, b"current launcher").unwrap();
            let rollback = rollback_path_for(&target);
            std::fs::write(&rollback, b"manual recovery copy").unwrap();
            write_prune_journal(
                root,
                &format!("apply-older-{name}.json"),
                "succeeded",
                &target,
                "2026-12-22T15:00:00Z",
            );
            write_prune_journal(
                root,
                &format!("apply-newer-{name}.json"),
                status,
                &target,
                newer_at,
            );
            prune_stale_update_helpers_with_active_helpers(root, Ok(0));
            assert!(
                rollback.is_file(),
                "newer {status} journal must keep its rollback copy"
            );
        }
    }

    #[test]
    fn startup_pruning_keeps_rollback_while_a_helper_is_active_or_unknown() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.exe");
        std::fs::write(&target, b"current launcher").unwrap();
        let rollback = rollback_path_for(&target);
        std::fs::write(&rollback, b"manual recovery copy").unwrap();
        write_prune_journal(
            root,
            "apply-succeeded.json",
            "succeeded",
            &target,
            "2026-12-22T15:30:00Z",
        );
        prune_stale_update_helpers_with_active_helpers(root, Ok(1));
        assert!(
            rollback.is_file(),
            "an active update helper must keep every rollback copy"
        );
        prune_stale_update_helpers_with_active_helpers(root, Err("synthetic check failure".into()));
        assert!(
            rollback.is_file(),
            "a failed helper check must keep every rollback copy"
        );
    }

    #[test]
    fn startup_pruning_removes_rollback_when_newest_journal_succeeded_and_no_helper_is_active() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.exe");
        std::fs::write(&target, b"current launcher").unwrap();
        let rollback = rollback_path_for(&target);
        std::fs::write(&rollback, b"old launcher").unwrap();
        write_prune_journal(
            root,
            "apply-older-failed.json",
            "rolledBack",
            &target,
            "2026-12-22T15:00:00Z",
        );
        write_prune_journal(
            root,
            "apply-newer-succeeded.json",
            "succeeded",
            &target,
            "2026-12-22T15:30:00Z",
        );
        prune_stale_update_helpers_with_active_helpers(root, Ok(0));
        assert!(
            !rollback.exists(),
            "newest succeeded journal with no active helper may prune rollback"
        );
    }

    #[test]
    fn stale_incoming_cleanup_refuses_to_delete_while_another_helper_is_active() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let target = root.join("OpenWF-Launcher.exe");
        std::fs::write(&target, b"launcher").unwrap();
        let incoming = incoming_path_for(&target);
        std::fs::write(&incoming, b"in-progress copy").unwrap();
        let error = ensure_incoming_available(&incoming, root, true)
            .expect_err("active helper must protect its incoming copy");
        assert!(error.contains("another update helper is active"));
        assert!(incoming.is_file());
        ensure_incoming_available(&incoming, root, false).expect("stale incoming copy is removed");
        assert!(!incoming.exists());
    }

    #[test]
    fn launcher_update_preflight_includes_staging_headroom_and_structured_shortfall() {
        let asset = 12 * 1024 * 1024;
        let required = launcher_update_required_bytes(asset);
        assert_eq!(required, asset + UPDATE_STAGING_HEADROOM_BYTES);
        let root = std::path::Path::new(r"C:\OpenWFTest");
        assert!(launcher_update_space_error(root, required, required).is_none());
        let error = launcher_update_space_error(root, required, required - 1)
            .expect("one byte short must fail preflight");
        assert_eq!(error.code, "insufficient_disk_space");
        assert!(error.retryable);
        let detail = error.detail.as_deref().unwrap();
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains(r"root=C:\OpenWFTest"));
        assert!(error.message.contains("stage the launcher update"));
    }
}
