//! Tauri-facing ownership of installed game builds and their local runtime.
//!
//! The web view supplies only an instance identifier. All executable and
//! runtime paths are derived from the launcher root, so these commands cannot
//! be used to start an arbitrary executable chosen by a page script.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, RwLock};
use std::time::Duration;

use openwf_core::recipes::BootstrapperDll;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::cache_storage::cleanup_installed_build_cache;
use crate::catalog_identity::catalog_storage_id;
use crate::install_service::{
    CachedBuildInstall, INSTALL_PLAN_SCHEMA_VERSION, InstallError, InstallObserver, InstallPlan,
    InstallProgress, InstallReceipt, install_cached_build_with,
};
use crate::installed_manifest::{
    InstalledManifest, InstalledVerification, load_manifest, verify_installed,
};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::launch_service::{LaunchError, LaunchOptions, ManagedLaunch, launch_local_with_options};
use crate::layout::LauncherLayout;
use crate::live_guard::{describe_running_warframes, running_external_warframe_processes};
use crate::player_data::{self, BackupReceipt, FreshReceipt, PlayerDataError, RestoreReceipt};
use crate::preferences::load_preferences;
use crate::runtime_manifest::verify_runtime;
use crate::server_data::read_configured_http_port;

const GAME_EXECUTABLE: &str = "Warframe.x64.exe";
const SERVER_ONLY_SESSION_ID: &str = "__server__";

#[derive(Debug)]
struct RootState {
    root: PathBuf,
    needs_setup: bool,
}

/// The single launcher root shared by every native subsystem.
///
/// Normal startup fixes the root before commands are registered. First-run
/// setup is the one exception: it activates the user's confirmed folder in
/// place once, while `needs_setup` is true. A saved runtime setting never
/// switches an already-configured process to a different folder.
#[derive(Debug)]
pub struct AppPaths {
    state: RwLock<RootState>,
    initial_setup_lock: StdMutex<()>,
}

impl AppPaths {
    pub fn new(root: PathBuf, needs_setup: bool) -> Self {
        Self {
            state: RwLock::new(RootState { root, needs_setup }),
            initial_setup_lock: StdMutex::new(()),
        }
    }

    /// Current active root, or the suggested default while first-run setup is
    /// still pending. Callers that write must respect `needs_setup`.
    pub fn root(&self) -> PathBuf {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .root
            .clone()
    }

    /// Centralized path resolver for the active root. All managed paths are
    /// derived from this layout instead of hardcoded joins at call sites.
    pub fn layout(&self) -> LauncherLayout {
        LauncherLayout::new(self.root())
    }

    pub fn needs_setup(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .needs_setup
    }

    /// Serialize the one-time initial activation and folder validation.
    pub(crate) fn lock_initial_setup(&self) -> MutexGuard<'_, ()> {
        self.initial_setup_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Activate the user's confirmed folder in place. Returns false if setup
    /// was already completed, so a racing second request cannot switch roots.
    pub(crate) fn activate_initial_root(&self, root: PathBuf) -> bool {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.needs_setup {
            return false;
        }
        state.root = root;
        state.needs_setup = false;
        true
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCommandError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
    /// Set when the action needs an elevated Windows process to proceed.
    pub requires_elevation: bool,
    /// Structured bind-check result for a `server_port_in_use` refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_conflict: Option<crate::server_ports::ServerPortCheck>,
    /// Exact Windows runtime packages/DLLs required before this launch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_prerequisites: Option<Vec<crate::vc_redist::MissingPrerequisite>>,
}

impl From<PlayerDataError> for SessionCommandError {
    fn from(error: PlayerDataError) -> Self {
        Self {
            code: error.code.to_owned(),
            message: error.message,
            detail: error.detail,
            retryable: error.retryable,
            requires_elevation: false,
            port_conflict: None,
            missing_prerequisites: None,
        }
    }
}

impl SessionCommandError {
    pub(crate) fn new(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            detail: None,
            retryable,
            requires_elevation: false,
            port_conflict: None,
            missing_prerequisites: None,
        }
    }

    pub(crate) fn with_port_conflict(
        mut self,
        conflict: crate::server_ports::ServerPortCheck,
    ) -> Self {
        self.port_conflict = Some(conflict);
        self
    }

    pub(crate) fn elevation_required(
        code: &str,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            requires_elevation: true,
            ..Self::new(code, message, retryable)
        }
    }
}

/// Refuse work that would write below the suggested default while first-run
/// setup still has not activated a confirmed launcher root.
pub(crate) fn ensure_configured(paths: &AppPaths, action: &str) -> Result<(), SessionCommandError> {
    if paths.needs_setup() {
        return Err(SessionCommandError::new(
            "runtime_not_ready",
            format!("Finish setting up OpenWF in Settings before {action}."),
            false,
        ));
    }
    Ok(())
}

/// Serialize session-guarded maintenance against jobs and live sessions.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn acquire_session_idle_maintenance(
    jobs: &JobManager,
    sessions: &SessionManager,
    jobs_code: &'static str,
    jobs_message: &'static str,
    session_code: &'static str,
    session_message: &'static str,
    busy_code: &'static str,
    busy_message: &'static str,
) -> Result<tokio::sync::MutexGuard<'static, ()>, SessionCommandError> {
    if jobs.has_active() {
        return Err(SessionCommandError::new(jobs_code, jobs_message, true));
    }
    if sessions.has_active_session().await {
        return Err(SessionCommandError::new(
            session_code,
            session_message,
            false,
        ));
    }
    crate::update_service::MAINTENANCE_LOCK
        .try_lock()
        .map_err(|_| SessionCommandError::new(busy_code, busy_message, true))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledInstance {
    pub id: String,
    /// Numeric game version from the installed manifest, when readable.
    pub version: String,
    /// Stable catalog identity; empty for legacy manifests.
    pub catalog_id: String,
    /// Installed DLL filename, or null for a registry-verified < U8 launch.
    pub bootstrapper_dll: Option<String>,
    /// Executable name from the manifest; older manifests use Warframe.x64.exe.
    pub executable_name: String,
    /// Build-specific language restrictions. Empty means unrestricted.
    pub supported_languages: Vec<String>,
    /// Build-specific graphics-driver restrictions. Empty means unrestricted.
    pub supported_graphics_drivers: Vec<String>,
    pub instance_directory: String,
    /// ok, damaged, missing_manifest, or invalid_manifest.
    pub integrity_status: String,
    /// Pinned optional patch available for this installed build, if any.
    pub optional_patch_label: Option<String>,
    /// True when the installed manifest records the exact pinned patch digest.
    pub optional_patch_applied: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovalReceipt {
    pub version: String,
    /// Directory that was permanently deleted.
    pub removed_from: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub instance_id: String,
    pub game_pid: Option<u32>,
    /// True when this session started the bundled local SpaceNinjaServer.
    pub server_managed: bool,
    /// True when this session runs SpaceNinjaServer without a game client.
    pub server_only: bool,
    pub server_pid: Option<u32>,
    /// Active SpaceNinjaServer loopback HTTP port for this session.
    pub http_port: Option<u16>,
    pub http_endpoint: Option<String>,
    pub https_endpoint: Option<String>,
    pub profile_directory: String,
    /// SpaceNinjaServer-owned persistent data; never inside a game instance.
    pub server_data_directory: String,
    /// Present only when this launch created an explicitly requested backup.
    pub player_data_backup: Option<BackupReceipt>,
}

impl SessionView {
    fn from_launch(instance_id: &str, launch: &ManagedLaunch) -> Self {
        Self {
            instance_id: instance_id.to_owned(),
            game_pid: launch.game_pid(),
            server_managed: launch.server_managed(),
            server_only: launch.server_only(),
            server_pid: launch.server_pid(),
            http_port: launch.http_port(),
            http_endpoint: launch.http_endpoint().map(str::to_owned),
            https_endpoint: launch.https_endpoint().map(str::to_owned),
            profile_directory: launch.profile_directory.to_string_lossy().into_owned(),
            server_data_directory: launch.server_data_directory.to_string_lossy().into_owned(),
            player_data_backup: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub running: bool,
    pub session: Option<SessionView>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Default)]
enum SessionState {
    #[default]
    Idle,
    Starting(String),
    Stopping(String),
    Active(String, ManagedLaunch),
}

#[derive(Debug, Default)]
pub struct SessionManager {
    state: StdMutex<SessionState>,
}

/// Resets an unfinished launch reservation if startup fails, unwinds, or its
/// future is dropped before the session becomes active. The state mutex is
/// never held across an await, so dropping the guard can always clear it.
struct StartingGuard<'a> {
    sessions: &'a SessionManager,
    instance_id: String,
    armed: bool,
}

impl<'a> StartingGuard<'a> {
    fn new(sessions: &'a SessionManager, instance_id: &str) -> Self {
        Self {
            sessions,
            instance_id: instance_id.to_owned(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.sessions.lock_state();
        if matches!(&*state, SessionState::Starting(id) if id == &self.instance_id) {
            *state = SessionState::Idle;
        }
    }
}

/// Reserves a game launch while keeping a pre-existing standalone server alive.
/// If preparation fails before activation, ownership of the server-only launch
/// returns to the active session slot instead of dropping (and killing) it.
struct AttachStartingGuard<'a> {
    sessions: &'a SessionManager,
    instance_id: String,
    launch: Option<ManagedLaunch>,
    armed: bool,
}

impl<'a> AttachStartingGuard<'a> {
    fn new(sessions: &'a SessionManager, instance_id: &str, launch: ManagedLaunch) -> Self {
        Self {
            sessions,
            instance_id: instance_id.to_owned(),
            launch: Some(launch),
            armed: true,
        }
    }

    fn launch_mut(&mut self) -> Option<&mut ManagedLaunch> {
        if self.armed {
            self.launch.as_mut()
        } else {
            None
        }
    }

    fn launch(&self) -> Option<&ManagedLaunch> {
        if self.armed {
            self.launch.as_ref()
        } else {
            None
        }
    }

    fn disarm_and_take(&mut self) -> Option<ManagedLaunch> {
        self.armed = false;
        self.launch.take()
    }
}

impl Drop for AttachStartingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(launch) = self.launch.take() else {
            return;
        };
        let mut state = self.sessions.lock_state();
        if matches!(&*state, SessionState::Starting(id) if id == &self.instance_id) {
            *state = SessionState::Active(SERVER_ONLY_SESSION_ID.to_owned(), launch);
        }
    }
}

/// Keeps an explicit Stop visible as an occupied session until teardown of
/// Warframe, SpaceNinjaServer, MongoDB, and the server fallback guard completes.
/// Dropping the guard after cancellation or unwinding always clears the slot.
struct StoppingGuard<'a> {
    sessions: &'a SessionManager,
    instance_id: String,
    armed: bool,
}

impl<'a> StoppingGuard<'a> {
    fn new(sessions: &'a SessionManager, instance_id: &str) -> Self {
        Self {
            sessions,
            instance_id: instance_id.to_owned(),
            armed: true,
        }
    }

    #[cfg(test)]
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.sessions.lock_state();
        if matches!(&*state, SessionState::Stopping(id) if id == &self.instance_id) {
            *state = SessionState::Idle;
        }
    }
}

impl SessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn mark_starting_for_test(&self, instance_id: &str) {
        *self.lock_state() = SessionState::Starting(instance_id.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn mark_stopping_for_test(&self, instance_id: &str) {
        *self.lock_state() = SessionState::Stopping(instance_id.to_owned());
    }

    fn lock_state(&self) -> MutexGuard<'_, SessionState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reap a normally exited game, stop its remaining owned process tree, and
    /// clear the slot. `expected_pid` scopes the background watcher to the
    /// launch it was created for so it cannot reap a newer session.
    pub(crate) async fn reap_if_game_exited(
        &self,
        expected_pid: Option<u32>,
    ) -> Option<SessionView> {
        enum ReapAction {
            None,
            KeepServer,
            Stop,
        }
        let mut stop_pair = None;
        let mut keep_server_pair = None;
        {
            let mut state = self.lock_state();
            let action = match &mut *state {
                SessionState::Active(_, launch) => {
                    if launch.server_only() {
                        if expected_pid.is_none() && !launch.is_running() {
                            ReapAction::Stop
                        } else {
                            ReapAction::None
                        }
                    } else if expected_pid.is_none_or(|pid| launch.game_pid() == Some(pid))
                        && launch.game_exited()
                    {
                        if launch.keep_server_after_game_exit() && launch.server_running() {
                            ReapAction::KeepServer
                        } else {
                            ReapAction::Stop
                        }
                    } else {
                        ReapAction::None
                    }
                }
                SessionState::Idle | SessionState::Starting(_) | SessionState::Stopping(_) => {
                    ReapAction::None
                }
            };
            match action {
                ReapAction::None => {}
                ReapAction::KeepServer => {
                    match std::mem::replace(&mut *state, SessionState::Idle) {
                        SessionState::Active(instance_id, launch) => {
                            keep_server_pair = Some((instance_id, launch));
                        }
                        _ => unreachable!("active state was checked above"),
                    }
                }
                ReapAction::Stop => match std::mem::replace(&mut *state, SessionState::Idle) {
                    SessionState::Active(instance_id, launch) => {
                        stop_pair = Some((instance_id, launch));
                    }
                    _ => unreachable!("active state was checked above"),
                },
            }
        }
        if let Some((instance_id, mut launch)) = keep_server_pair {
            let exit_code = launch.game_exit_code().flatten();
            let uptime = launch.game_uptime();
            if exit_code != Some(0) || uptime < Duration::from_secs(30) {
                crate::launcher_log::record_game_early_exit(
                    &instance_id,
                    exit_code,
                    uptime.as_millis(),
                );
            }
            launch.transition_to_server_only_after_game_exit();
            let mut launch = Some(launch);
            {
                let mut state = self.lock_state();
                if matches!(&*state, SessionState::Idle) {
                    *state = SessionState::Active(
                        SERVER_ONLY_SESSION_ID.to_owned(),
                        launch.take().expect("kept server launch"),
                    );
                }
            }
            if let Some(launch) = launch {
                launch.stop().await;
            }
            return None;
        }
        let (instance_id, mut launch) = stop_pair?;
        let exit_code = launch.game_exit_code().flatten();
        let uptime = launch.game_uptime();
        let view = SessionView::from_launch(&instance_id, &launch);
        if !launch.server_only() && (exit_code != Some(0) || uptime < Duration::from_secs(30)) {
            crate::launcher_log::record_game_early_exit(
                &instance_id,
                exit_code,
                uptime.as_millis(),
            );
        }
        launch.stop().await;
        Some(view)
    }

    /// Reap a standalone server-only session only when it still owns the
    /// expected SpaceNinjaServer process. Background watchers use this so an
    /// old watcher can never clear a newer standalone session.
    pub(crate) async fn reap_server_only_if_exited(
        &self,
        expected_server_pid: u32,
    ) -> Option<SessionView> {
        let stop_pair = {
            let mut state = self.lock_state();
            let should_stop = match &mut *state {
                SessionState::Active(instance_id, launch)
                    if instance_id == SERVER_ONLY_SESSION_ID && launch.server_only() =>
                {
                    launch.server_pid() == Some(expected_server_pid) && !launch.is_running()
                }
                _ => false,
            };
            if should_stop {
                match std::mem::replace(&mut *state, SessionState::Idle) {
                    SessionState::Active(instance_id, launch) => Some((instance_id, launch)),
                    _ => unreachable!("active server-only state was checked above"),
                }
            } else {
                None
            }
        };
        let (instance_id, launch) = stop_pair?;
        let view = SessionView::from_launch(&instance_id, &launch);
        launch.stop().await;
        Some(view)
    }

    /// Defensive reaping entry point used by status and session-guarded
    /// commands before they inspect occupancy.
    pub(crate) async fn reap_exited_game(&self) -> Option<SessionView> {
        self.reap_if_game_exited(None).await
    }

    /// True while any launcher-owned session is still active. A finished game
    /// triggers cleanup first, so server shutdown never deadlocks later actions.
    pub async fn is_occupied(&self) -> bool {
        self.reap_exited_game().await;
        self.has_active_session().await
    }

    /// Read-only occupancy check for status views; no process cleanup is run.
    pub async fn has_active_session(&self) -> bool {
        !matches!(&*self.lock_state(), SessionState::Idle)
    }

    #[cfg(test)]
    pub(crate) fn is_server_only_active(&self) -> bool {
        matches!(
            &*self.lock_state(),
            SessionState::Active(_, launch) if launch.server_only()
        )
    }

    /// Ports owned by the current launcher session, if any. Read-only.
    pub(crate) async fn owned_ports(&self) -> Option<crate::server_ports::LauncherOwnedPorts> {
        match &*self.lock_state() {
            SessionState::Active(_, launch) if launch.server_managed() => {
                Some(crate::server_ports::LauncherOwnedPorts {
                    http: launch.http_port()?,
                    https: launch.https_port()?,
                })
            }
            SessionState::Idle | SessionState::Starting(_) | SessionState::Stopping(_) => None,
            SessionState::Active(_, _) => None,
        }
    }

    /// Whether the active session has a launcher-managed server, or `None`
    /// when no session is active.
    pub(crate) async fn active_server_managed(&self) -> Option<bool> {
        match &*self.lock_state() {
            SessionState::Active(_, launch) => Some(launch.server_managed()),
            SessionState::Idle | SessionState::Starting(_) | SessionState::Stopping(_) => None,
        }
    }
}

pub(crate) fn validate_instance_id(id: &str) -> Result<(), SessionCommandError> {
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('.')
        || id.ends_with('.')
        || crate::layout::is_reserved_windows_device_name(id)
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(SessionCommandError::new(
            "invalid_instance_id",
            "That installed build identifier is not valid.",
            false,
        ));
    }
    Ok(())
}

fn installed_root(root: &Path) -> PathBuf {
    LauncherLayout::new(root).games_dir()
}

/// Player-data version tracking always uses the numeric game version from the
/// installed manifest, never the stable catalog key or its filesystem folder.
fn authorize_manifest_launch(
    root: &Path,
    manifest: &InstalledManifest,
    choice: Option<&str>,
) -> Result<Option<BackupReceipt>, PlayerDataError> {
    player_data::authorize_launch(root, &manifest.target_version, choice)
}

fn record_manifest_launch(
    root: &Path,
    manifest: &InstalledManifest,
) -> Result<(), PlayerDataError> {
    player_data::record_successful_launch(root, &manifest.target_version).map(|_| ())
}

async fn record_manifest_launch_command(
    root: PathBuf,
    manifest: InstalledManifest,
) -> Result<(), SessionCommandError> {
    let recorded = tokio::task::spawn_blocking(move || record_manifest_launch(&root, &manifest))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_worker_failed",
                format!("Recording the successful launch stopped unexpectedly: {error}"),
                true,
            )
        });
    match recorded {
        Ok(result) => result.map_err(SessionCommandError::from),
        Err(error) => Err(error),
    }
}

enum WatcherTick {
    Continue,
    Ended(Box<SessionView>),
    Exit,
}

async fn poll_game_session_watcher(
    sessions: &SessionManager,
    watched_pid: u32,
    expected_server_pid: &mut Option<u32>,
) -> WatcherTick {
    enum WatchStep {
        Continue,
        Game,
        ServerOnly(Option<u32>),
        Finished,
    }
    let step = {
        let state = sessions.lock_state();
        match &*state {
            SessionState::Starting(_) => WatchStep::Continue,
            SessionState::Active(_, launch) if launch.server_only() => {
                WatchStep::ServerOnly(launch.server_pid())
            }
            SessionState::Active(_, launch) if launch.game_pid() == Some(watched_pid) => {
                WatchStep::Game
            }
            SessionState::Idle | SessionState::Stopping(_) | SessionState::Active(_, _) => {
                WatchStep::Finished
            }
        }
    };
    match step {
        WatchStep::Continue => WatcherTick::Continue,
        WatchStep::Finished => WatcherTick::Exit,
        WatchStep::Game => match sessions.reap_if_game_exited(Some(watched_pid)).await {
            Some(ended) => WatcherTick::Ended(Box::new(ended)),
            None => WatcherTick::Continue,
        },
        WatchStep::ServerOnly(pid) => {
            let Some(pid) = pid else {
                return WatcherTick::Exit;
            };
            if let Some(expected) = *expected_server_pid {
                if expected != pid {
                    return WatcherTick::Exit;
                }
            } else {
                *expected_server_pid = Some(pid);
            }
            match sessions.reap_server_only_if_exited(pid).await {
                Some(ended) => WatcherTick::Ended(Box::new(ended)),
                None => WatcherTick::Continue,
            }
        }
    }
}

async fn poll_server_only_session_watcher(
    sessions: &SessionManager,
    expected_server_pid: u32,
) -> WatcherTick {
    let step = {
        let state = sessions.lock_state();
        match &*state {
            SessionState::Starting(_) => 0_u8,
            SessionState::Active(instance_id, launch)
                if instance_id == SERVER_ONLY_SESSION_ID
                    && launch.server_only()
                    && launch.server_pid() == Some(expected_server_pid) =>
            {
                1_u8
            }
            SessionState::Idle | SessionState::Stopping(_) | SessionState::Active(_, _) => 2_u8,
        }
    };
    match step {
        0 => WatcherTick::Continue,
        1 => match sessions
            .reap_server_only_if_exited(expected_server_pid)
            .await
        {
            Some(ended) => WatcherTick::Ended(Box::new(ended)),
            None => WatcherTick::Continue,
        },
        _ => WatcherTick::Exit,
    }
}

fn spawn_game_session_watcher(app: AppHandle, sessions: Arc<SessionManager>, watched_pid: u32) {
    tokio::spawn(async move {
        let mut expected_server_pid: Option<u32> = None;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match poll_game_session_watcher(&sessions, watched_pid, &mut expected_server_pid).await
            {
                WatcherTick::Continue => continue,
                WatcherTick::Ended(ended) => {
                    let _ = app.emit("session-ended", ended.as_ref());
                    break;
                }
                WatcherTick::Exit => break,
            }
        }
    });
}

fn spawn_server_only_session_watcher(
    app: AppHandle,
    sessions: Arc<SessionManager>,
    expected_server_pid: u32,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match poll_server_only_session_watcher(&sessions, expected_server_pid).await {
                WatcherTick::Continue => continue,
                WatcherTick::Ended(ended) => {
                    let _ = app.emit("session-ended", ended.as_ref());
                    break;
                }
                WatcherTick::Exit => break,
            }
        }
    });
}

fn spawn_watcher_for_rollback(app: AppHandle, sessions: Arc<SessionManager>) {
    let game_pid = {
        let state = sessions.lock_state();
        match &*state {
            SessionState::Active(_, launch) if !launch.server_only() => launch.game_pid(),
            _ => None,
        }
    };
    if let Some(game_pid) = game_pid {
        spawn_game_session_watcher(app, sessions, game_pid);
    }
}

fn ensure_no_external_live_warframe(root: &Path) -> Result<(), SessionCommandError> {
    let running = running_external_warframe_processes(root).map_err(|error| {
        SessionCommandError::new(
            "live_guard_failed",
            format!(
                "OpenWF could not check for live Warframe processes: {error}. No game was started."
            ),
            true,
        )
    })?;
    if running.is_empty() {
        return Ok(());
    }
    Err(SessionCommandError::new(
        "live_warframe_running",
        format!(
            "Close live Warframe before launching OpenWF. Running OpenWF alongside live Warframe risks an account ban. Detected: {}.",
            describe_running_warframes(&running)
        ),
        true,
    ))
}

/// Permanently delete one validated direct child of `<root>\Games`.
/// Runtime binaries, SNS data, profiles, caches, and logs are separate roots
/// and are never touched by this operation.
fn remove_instance_permanently(
    root: &Path,
    version: &str,
) -> Result<RemovalReceipt, SessionCommandError> {
    validate_instance_id(version)?;
    let games = installed_root(root);
    let candidate = games.join(version);
    let metadata = fs::symlink_metadata(&candidate).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SessionCommandError::new(
                "build_not_installed",
                "That build is not present in this launcher folder.",
                false,
            )
        } else {
            SessionCommandError::new(
                "remove_inspect_failed",
                format!("The game build folder could not be inspected: {error}"),
                true,
            )
        }
    })?;
    if !metadata.is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata)
        || candidate.parent() != Some(games.as_path())
    {
        return Err(SessionCommandError::new(
            "remove_unsafe_target",
            "Removal refused because the build path is not a regular direct instance directory.",
            false,
        ));
    }
    fs::remove_dir_all(&candidate).map_err(|error| {
        SessionCommandError::new(
            "remove_failed",
            format!("The game build could not be permanently deleted: {error}"),
            true,
        )
    })?;
    remove_instance_loadout(root, version);
    Ok(RemovalReceipt {
        version: version.to_owned(),
        removed_from: candidate.to_string_lossy().into_owned(),
    })
}

fn remove_instance_loadout(root: &Path, instance_id: &str) {
    let layout = LauncherLayout::new(root);
    for directory in [layout.mods_dir(), layout.mods_loadouts_dir()] {
        match fs::symlink_metadata(&directory) {
            Ok(metadata)
                if metadata.file_type().is_dir()
                    && !crate::file_ops::is_forbidden_link_reparse(&directory, &metadata) => {}
            Ok(_) => {
                crate::launcher_log::record_process(
                    "WARN",
                    "instance.loadout_cleanup_skipped",
                    &[
                        ("instance_id", instance_id),
                        ("path", directory.to_string_lossy().as_ref()),
                    ],
                );
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                let detail = error.to_string();
                crate::launcher_log::record_process(
                    "WARN",
                    "instance.loadout_cleanup_failed",
                    &[
                        ("instance_id", instance_id),
                        ("path", directory.to_string_lossy().as_ref()),
                        ("error", detail.as_str()),
                    ],
                );
                return;
            }
        }
    }
    let loadout = layout
        .mods_loadouts_dir()
        .join(format!("{instance_id}.json"));
    let metadata = match fs::symlink_metadata(&loadout) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "instance.loadout_cleanup_failed",
                &[
                    ("instance_id", instance_id),
                    ("path", loadout.to_string_lossy().as_ref()),
                    ("error", detail.as_str()),
                ],
            );
            return;
        }
    };
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(&loadout, &metadata)
    {
        return;
    }
    if let Err(error) = fs::remove_file(&loadout) {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "instance.loadout_cleanup_failed",
            &[
                ("instance_id", instance_id),
                ("path", loadout.to_string_lossy().as_ref()),
                ("error", detail.as_str()),
            ],
        );
    }
}

/// Permanently delete one installed game build without touching SpaceNinjaServer
/// profile data, runtime files, or caches. Active sessions and jobs must stop.
#[tauri::command]
pub async fn remove_installed(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<RemovalReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "uninstalling a game build")?;
    sessions.reap_exited_game().await;
    let _maintenance = acquire_session_idle_maintenance(
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        "remove_jobs_active",
        "Wait for the active job to finish before uninstalling a game build.",
        "remove_session_active",
                "Stop the current OpenWF session before uninstalling a game build. Player data stays in OpenWF-Core\\ServerData.",
        "remove_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || remove_instance_permanently(&root, &instance_id))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "remove_worker_failed",
                format!("Uninstalling the game build stopped unexpectedly: {error}"),
                true,
            )
        })?
}

/// A build is listed when its executable and any Bootstrapper required by its
/// integrity record exist. Legacy no-DLL launch records require only the exe.
fn scan_installed(root: &Path) -> Result<Vec<InstalledInstance>, SessionCommandError> {
    let directory = installed_root(root);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SessionCommandError::new(
                "installed_scan_failed",
                format!("The installed builds folder could not be read: {error}"),
                true,
            ));
        }
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_instance_id(&id).is_err() {
            continue;
        }
        let instance = entry.path();
        let manifest = load_manifest(&instance).ok();
        let bootstrapper_dll = match &manifest {
            Some(record) => record.bootstrapper_dll.clone(),
            // Legacy unmanaged manifests predate the optional field.
            None => Some(BootstrapperDll::Dwmapi.file_name().to_owned()),
        };
        let executable_name = manifest
            .as_ref()
            .map(|record| record.executable_name.clone())
            .unwrap_or_else(|| GAME_EXECUTABLE.to_owned());
        let bootstrapper_present = bootstrapper_dll
            .as_deref()
            .is_none_or(|dll| instance.join(dll).is_file());
        if instance.join(&executable_name).is_file() && bootstrapper_present {
            let integrity_status = match &manifest {
                Some(record) => crate::installed_manifest::verify_installed_with_manifest_cached(
                    &instance, record, false,
                )
                .status
                .to_owned(),
                None => verify_installed(&instance, false).status.to_owned(),
            };
            let optional_patch = manifest.as_ref().and_then(|record| {
                crate::user_install_import::optional_english_patch_for(
                    &record.catalog_id,
                    &record.target_version,
                )
                .ok()
                .flatten()
            });
            let optional_patch_label = optional_patch.map(|patch| patch.label.clone());
            let optional_patch_applied = match (manifest.as_ref(), optional_patch) {
                (Some(record), Some(patch)) => {
                    record.has_applied_optional_patch(&patch.id, &patch.sha256)
                }
                _ => false,
            };
            found.push(InstalledInstance {
                version: manifest
                    .as_ref()
                    .map(|value| value.target_version.clone())
                    .unwrap_or_else(|| id.clone()),
                catalog_id: manifest
                    .as_ref()
                    .map(|value| value.catalog_id.clone())
                    .unwrap_or_default(),
                bootstrapper_dll,
                executable_name,
                supported_languages: manifest
                    .as_ref()
                    .map(|record| record.supported_languages.clone())
                    .unwrap_or_default(),
                supported_graphics_drivers: manifest
                    .as_ref()
                    .map(|record| record.supported_graphics_drivers.clone())
                    .unwrap_or_default(),
                id,
                instance_directory: instance.to_string_lossy().into_owned(),
                integrity_status,
                optional_patch_label,
                optional_patch_applied,
            });
        }
    }
    found.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(found)
}

/// A build is listed only when the two required launch files exist. This is
/// installation discovery, not a claim that every file is integrity-verified.
#[tauri::command]
pub async fn list_installed(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<Vec<InstalledInstance>, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || scan_installed(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "installed_scan_failed",
                format!("The installed-build scan stopped unexpectedly: {error}"),
                true,
            )
        })?
}

/// Check an installed build without modifying it. Quick mode checks all
/// recorded file sizes and hashes the core executable/DLL; deep mode hashes
/// every recorded file and can take much longer for a 50+ GiB build.
#[tauri::command]
pub async fn verify_installed_files(
    instance_id: String,
    deep: bool,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<InstalledVerification, SessionCommandError> {
    validate_instance_id(&instance_id)?;
    let instance = installed_root(&paths.root()).join(&instance_id);
    if !instance.is_dir() {
        return Err(SessionCommandError::new(
            "build_not_installed",
            "That build is not present in this launcher folder.",
            false,
        ));
    }
    tokio::task::spawn_blocking(move || {
        crate::installed_manifest::verify_installed_cached(&instance, deep)
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "verify_worker_failed",
            format!("The integrity check stopped unexpectedly: {error}"),
            true,
        )
    })
}

fn launch_preflight(
    root: &Path,
    instance: &Path,
    verify_local_runtime: bool,
) -> Result<InstalledManifest, SessionCommandError> {
    let integrity = crate::installed_manifest::verify_installed_for_launch(instance);
    if integrity.status != "ok" {
        let (code, message) = match integrity.status {
            "missing_manifest" => (
                "installed_manifest_missing",
                "This installation has no integrity record. Reinstall it from the verified cache before launching.",
            ),
            "invalid_manifest" => (
                "installed_manifest_invalid",
                "This installation's integrity record is invalid. Reinstall it from the verified cache before launching.",
            ),
            _ => (
                "installed_files_damaged",
                "This installation is missing or has modified files. Run Verify for details, then repair or reinstall it.",
            ),
        };
        let detail = if integrity.issues.is_empty() {
            None
        } else {
            Some(
                integrity
                    .issues
                    .iter()
                    .take(8)
                    .map(|issue| format!("{}: {}", issue.path, issue.kind))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        };
        return Err(SessionCommandError {
            code: code.to_owned(),
            message: message.to_owned(),
            detail,
            retryable: false,
            requires_elevation: false,
            port_conflict: None,
            missing_prerequisites: None,
        });
    }
    let manifest = load_manifest(instance).map_err(|error| {
        SessionCommandError::new(
            "installed_manifest_invalid",
            format!("This installation's integrity record could not be read: {error}"),
            false,
        )
    })?;
    if verify_local_runtime {
        verify_runtime(root).map_err(|error| {
            SessionCommandError::new(
                "runtime_invalid",
                format!("The bundled local runtime is missing or damaged: {error}"),
                false,
            )
        })?;
    }
    Ok(manifest)
}

fn ensure_launch_ports_available(root: &Path) -> Result<(), SessionCommandError> {
    let (http_port, https_port) =
        crate::server_data::read_configured_ports(root).map_err(|error| {
            SessionCommandError::new(
                "invalid_server_config",
                format!("The local server ports could not be read: {error}"),
                false,
            )
        })?;
    let check = crate::server_ports::check_ports(http_port, https_port, None);
    if check.has_external_conflict() {
        Err(crate::config_service::port_conflict_error(check))
    } else {
        Ok(())
    }
}

/// Launch is refused while any job or maintenance/update/repair/config/cache
/// mutation owns the lifecycle gate.
pub(crate) fn ensure_launch_not_blocked(jobs_active: bool) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(SessionCommandError::new(
            "launch_jobs_active",
            "Wait for the active preparation, installation, or setup job to finish before launching.",
            true,
        ));
    }
    if crate::update_service::MAINTENANCE_LOCK.try_lock().is_err() {
        return Err(SessionCommandError::new(
            "launch_maintenance_busy",
            "An update, repair, or settings change is in progress. Wait for it to finish before launching.",
            true,
        ));
    }
    Ok(())
}

fn launch_jobs_active_error() -> SessionCommandError {
    SessionCommandError::new(
        "launch_jobs_active",
        "Wait for the active preparation, installation, or setup job to finish before launching.",
        true,
    )
}

fn session_already_running_error() -> SessionCommandError {
    SessionCommandError::new(
        "session_already_running",
        "An OpenWF session started by this launcher is already running or starting.",
        false,
    )
}

fn launch_maintenance_busy_error() -> SessionCommandError {
    SessionCommandError::new(
        "launch_maintenance_busy",
        "An update, repair, or settings change is in progress. Wait for it to finish before launching.",
        true,
    )
}

fn missing_prerequisites_error(
    status: &crate::vc_redist::WindowsPrerequisiteStatus,
) -> SessionCommandError {
    let mut error = SessionCommandError::new("vc_redist_missing", status.install_message(), true);
    error.missing_prerequisites = Some(status.missing.clone());
    error
}

fn launch_error_to_command(error: LaunchError) -> SessionCommandError {
    let code = match &error {
        LaunchError::LiveWarframeRunning(_) => "live_warframe_running",
        LaunchError::LiveGuard(_) => "live_guard_failed",
        LaunchError::InvalidLayout(_) => "runtime_incomplete",
        LaunchError::RuntimeInvalid(_) => "runtime_invalid",
        LaunchError::Config(_) => "invalid_client_config",
        LaunchError::Prepare(_) => "runtime_start_failed",
        LaunchError::ServerExited {
            vc_redist_missing: true,
            ..
        } => "vc_redist_missing",
        LaunchError::ServerExited { .. } => "server_exited",
        LaunchError::ServerTimeout(_) => "server_timeout",
        LaunchError::GameStart(_) => "game_start_failed",
        LaunchError::ChatServerRequired(_) => "chat_server_required",
    };
    let message = if code == "vc_redist_missing" {
        crate::vc_redist::VC_REDIST_REQUIRED_MESSAGE.to_owned()
    } else {
        error.to_string()
    };
    SessionCommandError {
        code: code.to_owned(),
        message,
        detail: None,
        retryable: !matches!(
            code,
            "runtime_incomplete" | "runtime_invalid" | "live_guard_failed" | "chat_server_required"
        ),
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    }
}

#[tauri::command]
pub async fn launch_instance(
    instance_id: String,
    player_data_choice: Option<String>,
    acknowledge_missing_chat_server: Option<bool>,
    app: AppHandle,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<SessionView, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let result: Result<SessionView, SessionCommandError> = async {
    ensure_configured(paths.as_ref(), "launching a game build")?;
    validate_instance_id(&instance_id)?;
    let instance = installed_root(&paths.root()).join(&instance_id);
    if !instance.is_dir() {
        return Err(SessionCommandError::new(
            "instance_not_found",
            "That build is not installed in this launcher folder.",
            false,
        ));
    }
    ensure_launch_not_blocked(jobs.has_active())?;
    let root = paths.root();
    let layout = LauncherLayout::new(&root);
    let node = layout.node_exe();
    let server = layout.server_dir();
    let logs = layout.runtime_logs_dir();
    let profile = instance.join("profile");

    // Reserve the session slot before any slow preparation so status, stop,
    // port checks, and support reports never wait behind prelaunch work.
    let (stale, attached_launch) = {
        let mut state = sessions.lock_state();
        match &mut *state {
            SessionState::Starting(_) | SessionState::Stopping(_) => {
                return Err(session_already_running_error());
            }
            SessionState::Active(_, existing) => {
                if existing.is_running() {
                    if !existing.server_only() {
                        return Err(session_already_running_error());
                    }
                    match std::mem::replace(
                        &mut *state,
                        SessionState::Starting(instance_id.clone()),
                    ) {
                        SessionState::Active(_, launch) => (None, Some(launch)),
                        _ => unreachable!("active state was checked above"),
                    }
                } else {
                    match std::mem::replace(
                        &mut *state,
                        SessionState::Starting(instance_id.clone()),
                    ) {
                        SessionState::Active(_, stale) => (Some(stale), None),
                        _ => unreachable!("active state was checked above"),
                    }
                }
            }
            SessionState::Idle => {
                *state = SessionState::Starting(instance_id.clone());
                (None, None)
            }
        }
    };
    let mut starting = StartingGuard::new(sessions.inner().as_ref(), &instance_id);
    let attach_mode = attached_launch.is_some();
    let mut attach_guard = attached_launch.map(|launch| {
        AttachStartingGuard::new(sessions.inner().as_ref(), &instance_id, launch)
    });
    if let Some(stale) = stale {
        stale.stop().await;
    }
    let Ok(_maintenance_guard) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return Err(launch_maintenance_busy_error());
    };
    if jobs.has_active() {
        return Err(launch_jobs_active_error());
    }
    // This read-only base + PE-import check must happen before component
    // updates, downgrade backups, or any SpaceNinjaServer process start.
    let prerequisite_root = root.clone();
    let prerequisite_instance = instance_id.clone();
    let prerequisites = tokio::task::spawn_blocking(move || {
        crate::vc_redist::check_windows_prerequisites_for_launch(
            &prerequisite_root,
            &prerequisite_instance,
        )
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "vc_redist_check_failed",
            format!(
                "The Windows runtime prerequisite scan stopped unexpectedly: {error}. No game or server was started."
            ),
            true,
        )
    })?;
    if !prerequisites.installed {
        return Err(missing_prerequisites_error(&prerequisites));
    }
    let preferences = load_preferences(&root).map_err(|error| SessionCommandError {
        code: error.code.to_owned(),
        message: error.message,
        detail: error.detail,
        retryable: error.retryable,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })?;
    let uses_local_server = attach_mode || preferences.auto_start_server;
    if uses_local_server {
        crate::server_data::recover_server_fallback_label(&root).map_err(|error| {
            SessionCommandError::new(
                "fallback_label_recovery_failed",
                format!("The previous server fallback build label could not be restored: {error}"),
                true,
            )
        })?;
    }
    // Component checks happen before launch preflight so a newer Bootstrapper
    // DLL/hotfix can be sealed into the instance manifest first. They only
    // add non-fatal warnings to logs; existing local files remain usable.
    // An attached launch never updates the already-running server runtime.
    let mut update_preferences = preferences.clone();
    if attach_mode {
        update_preferences.auto_start_server = false;
    }
    if update_preferences.auto_update_bootstrapper
        || (update_preferences.auto_start_server && update_preferences.auto_update_server)
    {
        let _ = crate::update_service::apply_prelaunch_updates(
            &root,
            &instance,
            &update_preferences,
        )
        .await;
    }
    let preflight_root = root.clone();
    let preflight_instance = instance.clone();
    let verify_local_runtime = uses_local_server;
    let manifest =
        tokio::task::spawn_blocking(move || {
            launch_preflight(&preflight_root, &preflight_instance, verify_local_runtime)
        })
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "launch_preflight_failed",
                    format!("The launch integrity check stopped unexpectedly: {error}"),
                    true,
                )
            })??;
    // This guard deliberately runs before authorize_manifest_launch, which may
    // copy a 300+ MB downgrade backup. Live Warframe must block that backup.
    ensure_no_external_live_warframe(&root)?;
    if uses_local_server
        && acknowledge_missing_chat_server != Some(true)
        && let Some(warning) = crate::launch_service::chat_server_warning(&root, &manifest)
    {
        return Err(SessionCommandError::new(
            "chat_server_required",
            warning,
            false,
        ));
    }
    if preferences.auto_start_server && !attach_mode {
        // Real bind checks catch IIS, VMware, and other host listeners before any
        // backup or server start. The slot is held, so no launcher session owns
        // these ports; a failure carries the verified replacement pair.
        let port_root = root.clone();
        tokio::task::spawn_blocking(move || ensure_launch_ports_available(&port_root))
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "server_port_check_failed",
                    format!("The local port check stopped unexpectedly: {error}"),
                    true,
                )
            })??;
    }
    let backup = if uses_local_server {
        let auth_root = root.clone();
        let auth_manifest = manifest.clone();
        let auth_choice = player_data_choice.clone();
        tokio::task::spawn_blocking(move || {
            authorize_manifest_launch(&auth_root, &auth_manifest, auth_choice.as_deref())
        })
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_worker_failed",
                format!("The player-data safety check stopped unexpectedly: {error}"),
                true,
            )
        })??
    } else {
        None
    };
    if let Some(mut guard) = attach_guard.take() {
        let allow_missing_chat = acknowledge_missing_chat_server == Some(true);
        let Some(launch) = guard.launch_mut() else {
            return Err(SessionCommandError::new(
                "launch_attach_unavailable",
                "The standalone SpaceNinjaServer launcher state was unavailable.",
                true,
            ));
        };
        crate::launch_service::attach_game_to_existing_server(
            launch,
            &root,
            &instance,
            &profile,
            allow_missing_chat,
        )
        .await
        .map_err(launch_error_to_command)?;
        let mut view = SessionView::from_launch(
            &instance_id,
            guard.launch().expect("attached launch remains owned by the guard"),
        );
        if let Err(error) = record_manifest_launch_command(root.clone(), manifest.clone()).await {
            if let Some(launch) = guard.launch_mut() {
                let _ = launch.stop_game_and_keep_server().await;
            }
            return Err(error);
        }
        view.player_data_backup = backup;
        let Some(watched_pid) = guard.launch().and_then(|launch| launch.game_pid()) else {
            if let Some(launch) = guard.launch_mut() {
                let _ = launch.stop_game_and_keep_server().await;
            }
            return Err(SessionCommandError::new(
                "game_start_failed",
                "The game process did not start.",
                true,
            ));
        };
        let reservation_still_mine = {
            let state = sessions.lock_state();
            matches!(&*state, SessionState::Starting(id) if id == &instance_id)
        };
        if !reservation_still_mine {
            if let Some(launch) = guard.launch_mut() {
                let _ = launch.stop_game_and_keep_server().await;
            }
            return Err(SessionCommandError::new(
                "session_state_changed",
                "The launch reservation was cleared before the session became active.",
                true,
            ));
        }
        let launch = guard.disarm_and_take().expect("attached launch");
        {
            let mut state = sessions.lock_state();
            debug_assert!(matches!(&*state, SessionState::Starting(id) if id == &instance_id));
            *state = SessionState::Active(instance_id.clone(), launch);
        }
        starting.disarm();
        spawn_game_session_watcher(app.clone(), Arc::clone(sessions.inner()), watched_pid);
        return Ok(view);
    }
    let launched = launch_local_with_options(
        &instance,
        &profile,
        &node,
        &server,
        &logs,
        std::time::Duration::from_secs(30),
        LaunchOptions {
            show_server_console: preferences.auto_start_server
                && preferences.keep_server_console_open,
            allow_missing_chat_server: acknowledge_missing_chat_server == Some(true),
            start_local_server: preferences.auto_start_server,
        },
    )
    .await
    .map_err(launch_error_to_command)?;
    let mut view = SessionView::from_launch(&instance_id, &launched);
    if uses_local_server
        && let Err(error) = record_manifest_launch_command(root, manifest.clone()).await
    {
        launched.stop().await;
        return Err(error);
    }
    view.player_data_backup = backup;
    let Some(watched_pid) = launched.game_pid() else {
        launched.stop().await;
        return Err(SessionCommandError::new(
            "game_start_failed",
            "The game process did not start.",
            true,
        ));
    };
    let reservation_still_mine = {
        let state = sessions.lock_state();
        matches!(&*state, SessionState::Starting(id) if id == &instance_id)
    };
    if !reservation_still_mine {
        launched.stop().await;
        return Err(SessionCommandError::new(
            "session_state_changed",
            "The launch reservation was cleared before the session became active.",
            true,
        ));
    }
    {
        let mut state = sessions.lock_state();
        debug_assert!(matches!(&*state, SessionState::Starting(id) if id == &instance_id));
        *state = SessionState::Active(instance_id, launched);
    }
    starting.disarm();
    spawn_game_session_watcher(app.clone(), Arc::clone(sessions.inner()), watched_pid);
        Ok(view)
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "launch_instance",
            error,
            &[("instance_id", log_instance_id.as_str())],
        );
    }
    result
}

fn standalone_server_launch_options() -> LaunchOptions {
    LaunchOptions {
        show_server_console: true,
        allow_missing_chat_server: false,
        start_local_server: true,
    }
}

#[derive(Debug)]
enum ServerStartOutcome {
    Standalone(SessionView),
    Attached(SessionView),
}

/// Keeps ownership of a running client-only game while a standalone server is
/// being started for it. Any failure or cancellation before activation
/// restores the original launch to the active slot with the game untouched.
struct ServerAttachStartingGuard<'a> {
    sessions: &'a SessionManager,
    session_id: String,
    launch: Option<ManagedLaunch>,
    armed: bool,
}

impl<'a> ServerAttachStartingGuard<'a> {
    fn new(sessions: &'a SessionManager, session_id: String, launch: ManagedLaunch) -> Self {
        Self {
            sessions,
            session_id,
            launch: Some(launch),
            armed: true,
        }
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn launch_mut(&mut self) -> Option<&mut ManagedLaunch> {
        if self.armed {
            self.launch.as_mut()
        } else {
            None
        }
    }

    fn disarm_and_take(&mut self) -> Option<ManagedLaunch> {
        self.armed = false;
        self.launch.take()
    }
}

impl Drop for ServerAttachStartingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(launch) = self.launch.take() else {
            return;
        };
        let mut state = self.sessions.lock_state();
        if matches!(&*state, SessionState::Starting(id) if id == &self.session_id) {
            *state = SessionState::Active(self.session_id.clone(), launch);
        }
    }
}

fn session_state_changed_error() -> SessionCommandError {
    SessionCommandError::new(
        "session_state_changed",
        "The server launch reservation was cleared before the session became active.",
        true,
    )
}

/// Reserve the session slot, run the caller's server preflight/start work, and
/// either activate a standalone server-only session or attach the started
/// server to a currently running client-only game session.
async fn start_server_only_on_sessions<F, Fut>(
    sessions: &SessionManager,
    start_local_server: F,
) -> Result<ServerStartOutcome, SessionCommandError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<ManagedLaunch, SessionCommandError>>,
{
    enum Reservation {
        Standalone(Option<ManagedLaunch>),
        Attach {
            session_id: String,
            launch: ManagedLaunch,
        },
    }
    enum ActiveDecision {
        RunningClientOnly(String),
        Stale,
    }

    // Reserve the session slot before any update, prerequisite, port, or
    // startup work so status, stop, and close guards see a pending session.
    let reservation = {
        let mut state = sessions.lock_state();
        let decision = match &mut *state {
            SessionState::Starting(_) | SessionState::Stopping(_) => {
                return Err(session_already_running_error());
            }
            SessionState::Idle => None,
            SessionState::Active(instance_id, existing) => {
                if existing.is_running() {
                    if existing.server_managed() {
                        return Err(session_already_running_error());
                    }
                    Some(ActiveDecision::RunningClientOnly(instance_id.clone()))
                } else {
                    Some(ActiveDecision::Stale)
                }
            }
        };
        match decision {
            None => {
                *state = SessionState::Starting(SERVER_ONLY_SESSION_ID.to_owned());
                Reservation::Standalone(None)
            }
            Some(ActiveDecision::Stale) => match std::mem::replace(
                &mut *state,
                SessionState::Starting(SERVER_ONLY_SESSION_ID.to_owned()),
            ) {
                SessionState::Active(_, stale) => Reservation::Standalone(Some(stale)),
                _ => unreachable!("active state was checked above"),
            },
            Some(ActiveDecision::RunningClientOnly(session_id)) => {
                match std::mem::replace(&mut *state, SessionState::Starting(session_id.clone())) {
                    SessionState::Active(_, launch) => Reservation::Attach { session_id, launch },
                    _ => unreachable!("active state was checked above"),
                }
            }
        }
    };

    let (mut attach_guard, mut starting, stale) = match reservation {
        Reservation::Attach { session_id, launch } => (
            Some(ServerAttachStartingGuard::new(sessions, session_id, launch)),
            None,
            None,
        ),
        Reservation::Standalone(stale) => (
            None,
            Some(StartingGuard::new(sessions, SERVER_ONLY_SESSION_ID)),
            stale,
        ),
    };
    if let Some(stale) = stale {
        stale.stop().await;
    }

    // A failure here drops the started server launch (and its own job), while
    // the guards below restore or clear the reserved session slot.
    let launched = start_local_server().await?;

    if let Some(mut guard) = attach_guard.take() {
        let session_id = guard.session_id().to_owned();
        let reservation_still_mine = {
            let state = sessions.lock_state();
            matches!(&*state, SessionState::Starting(id) if id == &session_id)
        };
        if !reservation_still_mine {
            launched.stop().await;
            return Err(session_state_changed_error());
        }
        let Some(existing) = guard.launch_mut() else {
            launched.stop().await;
            return Err(session_state_changed_error());
        };
        if !existing.is_running() {
            let existing = guard
                .disarm_and_take()
                .expect("exited client-only launch remains owned");
            drop(existing);
            let view = SessionView::from_launch(SERVER_ONLY_SESSION_ID, &launched);
            let reservation_still_mine = {
                let state = sessions.lock_state();
                matches!(&*state, SessionState::Starting(id) if id == &session_id)
            };
            if !reservation_still_mine {
                launched.stop().await;
                return Err(session_state_changed_error());
            }
            {
                let mut state = sessions.lock_state();
                debug_assert!(matches!(&*state, SessionState::Starting(id) if id == &session_id));
                *state = SessionState::Active(SERVER_ONLY_SESSION_ID.to_owned(), launched);
            }
            return Ok(ServerStartOutcome::Standalone(view));
        }
        if let Err(error) = existing.attach_started_server(launched) {
            return Err(launch_error_to_command(error));
        }
        let launch = guard
            .disarm_and_take()
            .expect("attached client-only launch remains owned");
        let view = SessionView::from_launch(&session_id, &launch);
        {
            let mut state = sessions.lock_state();
            debug_assert!(matches!(&*state, SessionState::Starting(id) if id == &session_id));
            *state = SessionState::Active(session_id, launch);
        }
        return Ok(ServerStartOutcome::Attached(view));
    }

    let view = SessionView::from_launch(SERVER_ONLY_SESSION_ID, &launched);
    let reservation_still_mine = {
        let state = sessions.lock_state();
        matches!(&*state, SessionState::Starting(id) if id == SERVER_ONLY_SESSION_ID)
    };
    if !reservation_still_mine {
        launched.stop().await;
        return Err(session_state_changed_error());
    }
    {
        let mut state = sessions.lock_state();
        debug_assert!(
            matches!(&*state, SessionState::Starting(id) if id == SERVER_ONLY_SESSION_ID)
        );
        *state = SessionState::Active(SERVER_ONLY_SESSION_ID.to_owned(), launched);
    }
    starting
        .as_mut()
        .expect("standalone start owns a reservation guard")
        .disarm();
    Ok(ServerStartOutcome::Standalone(view))
}

#[tauri::command]
pub async fn start_server_only(
    app: AppHandle,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<SessionView, SessionCommandError> {
    let result: Result<SessionView, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "starting the standalone server")?;
        ensure_launch_not_blocked(jobs.has_active())?;
        let root = paths.root();
        let layout = LauncherLayout::new(&root);
        let node = layout.node_exe();
        let server = layout.server_dir();
        let logs = layout.runtime_logs_dir();
        let job_manager = Arc::clone(jobs.inner());
        let session_manager = Arc::clone(sessions.inner());

        let outcome = start_server_only_on_sessions(session_manager.as_ref(), move || async move {
            let Ok(_maintenance_guard) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
                return Err(launch_maintenance_busy_error());
            };
            if job_manager.has_active() {
                return Err(launch_jobs_active_error());
            }

            // mongod needs the x64 MSVC 14.x runtime. This read-only check happens
            // before any SpaceNinjaServer update or process start.
            let vc_status =
                tokio::task::spawn_blocking(crate::vc_redist::check_vc_redist_status)
                    .await
                    .map_err(|error| {
                        SessionCommandError::new(
                            "vc_redist_check_failed",
                            format!(
                                "The Visual C++ runtime check stopped unexpectedly: {error}. SpaceNinjaServer was not started."
                            ),
                            true,
                        )
                    })?;
            if !vc_status.installed {
                return Err(SessionCommandError::new(
                    "vc_redist_missing",
                    crate::vc_redist::VC_REDIST_REQUIRED_MESSAGE,
                    true,
                ));
            }
            let preferences = load_preferences(&root).map_err(|error| SessionCommandError {
                code: error.code.to_owned(),
                message: error.message,
                detail: error.detail,
                retryable: error.retryable,
                requires_elevation: false,
                port_conflict: None,
                missing_prerequisites: None,
            })?;
            if preferences.auto_update_server {
                let _ = crate::server_updates::update_space_ninja_server(&root).await;
            }
            let port_root = root.clone();
            tokio::task::spawn_blocking(move || ensure_launch_ports_available(&port_root))
                .await
                .map_err(|error| {
                    SessionCommandError::new(
                        "server_port_check_failed",
                        format!("The local port check stopped unexpectedly: {error}"),
                        true,
                    )
                })??;
            crate::launch_service::launch_server_only_with_options(
                &server,
                &logs,
                &node,
                Duration::from_secs(30),
                standalone_server_launch_options(),
            )
            .await
            .map_err(launch_error_to_command)
        })
        .await;

        match outcome {
            Ok(ServerStartOutcome::Standalone(view)) => {
                if let Some(server_pid) = view.server_pid {
                    spawn_server_only_session_watcher(
                        app.clone(),
                        Arc::clone(&session_manager),
                        server_pid,
                    );
                }
                Ok(view)
            }
            Ok(ServerStartOutcome::Attached(view)) => {
                if let Some(game_pid) = view.game_pid {
                    spawn_game_session_watcher(
                        app.clone(),
                        Arc::clone(&session_manager),
                        game_pid,
                    );
                }
                Ok(view)
            }
            Err(error) => {
                spawn_watcher_for_rollback(app.clone(), Arc::clone(&session_manager));
                Err(error)
            }
        }
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure("start_server_only", error, &[]);
    }
    result
}

#[tauri::command]
pub async fn backup_player_data(
    name: Option<String>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<BackupReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "backing up player data")?;
    sessions.reap_exited_game().await;
    let _maintenance = acquire_session_idle_maintenance(
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        "player_data_jobs_active",
        "Wait for the active job to finish before backing up player data.",
        "player_data_in_use",
        "Stop OpenWF before backing up player data.",
        "player_data_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || player_data::backup_snapshot(&root, name))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_backup_failed",
                format!("The player-data backup stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn restore_player_data(
    snapshot_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<RestoreReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "restoring player data")?;
    sessions.reap_exited_game().await;
    let _maintenance = acquire_session_idle_maintenance(
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        "player_data_jobs_active",
        "Wait for the active job to finish before restoring player data.",
        "player_data_in_use",
        "Stop OpenWF before restoring player data.",
        "player_data_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || player_data::restore_snapshot(&root, &snapshot_id))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_restore_failed",
                format!("The player-data restore stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn start_fresh_player_data(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<FreshReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "starting fresh player data")?;
    sessions.reap_exited_game().await;
    let _maintenance = acquire_session_idle_maintenance(
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        "player_data_jobs_active",
        "Wait for the active job to finish before starting fresh player data.",
        "player_data_in_use",
        "Stop OpenWF before starting fresh player data.",
        "player_data_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || player_data::start_fresh(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_fresh_failed",
                format!("Preparing fresh player data stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn trash_player_data(
    snapshot_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<player_data::TrashPlayerDataReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "deleting a saved player-data backup")?;
    sessions.reap_exited_game().await;
    let _maintenance = acquire_session_idle_maintenance(
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        "player_data_jobs_active",
        "Wait for the active job to finish before permanently deleting a saved player-data backup.",
        "player_data_in_use",
        "Stop OpenWF before permanently deleting a saved player-data backup.",
        "player_data_busy",
        "Another update, repair, or maintenance operation is already running.",
    )
    .await?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || player_data::delete_snapshot(&root, &snapshot_id))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "player_data_delete_failed",
                format!("Deleting the saved backup stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(Into::into)
}

#[tauri::command]
pub async fn session_status(
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<SessionStatus, SessionCommandError> {
    sessions.reap_exited_game().await;
    let mut state = sessions.lock_state();
    match &mut *state {
        SessionState::Active(instance_id, launch) => {
            let running = launch.is_running();
            Ok(SessionStatus {
                running,
                session: Some(SessionView::from_launch(instance_id, launch)),
            })
        }
        SessionState::Idle | SessionState::Starting(_) | SessionState::Stopping(_) => {
            Ok(SessionStatus {
                running: false,
                session: None,
            })
        }
    }
}

#[tauri::command]
pub async fn stop_session(
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<SessionView, SessionCommandError> {
    stop_active_session(sessions.inner().as_ref()).await
}

async fn stop_active_session(
    sessions: &SessionManager,
) -> Result<SessionView, SessionCommandError> {
    let active = {
        let mut state = sessions.lock_state();
        match &*state {
            SessionState::Starting(_) => {
                return Err(SessionCommandError::new(
                    "session_starting",
                    "The OpenWF session is still starting. Wait until it is running before stopping it.",
                    true,
                ));
            }
            SessionState::Stopping(_) => {
                return Err(SessionCommandError::new(
                    "session_stopping",
                    "The OpenWF session is already stopping. Wait until it finishes.",
                    true,
                ));
            }
            SessionState::Idle => {
                return Err(SessionCommandError::new(
                    "session_not_running",
                    "There is no OpenWF session owned by this launcher to stop.",
                    false,
                ));
            }
            SessionState::Active(instance_id, _) => {
                let stopping = SessionState::Stopping(instance_id.clone());
                match std::mem::replace(&mut *state, stopping) {
                    SessionState::Active(instance_id, launch) => (instance_id, launch),
                    _ => unreachable!("active state was checked above"),
                }
            }
        }
    };
    let (instance_id, launch) = active;
    let guard = StoppingGuard::new(sessions, &instance_id);
    let view = SessionView::from_launch(&instance_id, &launch);
    launch.stop().await;
    drop(guard);
    Ok(view)
}

struct KeepServerStoppingGuard<'a> {
    sessions: &'a SessionManager,
    instance_id: String,
    launch: Option<ManagedLaunch>,
    armed: bool,
}

impl<'a> KeepServerStoppingGuard<'a> {
    fn new(sessions: &'a SessionManager, instance_id: String, launch: ManagedLaunch) -> Self {
        Self {
            sessions,
            instance_id,
            launch: Some(launch),
            armed: true,
        }
    }

    fn launch_mut(&mut self) -> Option<&mut ManagedLaunch> {
        if self.armed {
            self.launch.as_mut()
        } else {
            None
        }
    }

    fn disarm_and_take(&mut self) -> Option<ManagedLaunch> {
        self.armed = false;
        self.launch.take()
    }
}

impl Drop for KeepServerStoppingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(launch) = self.launch.take() else {
            return;
        };
        let mut state = self.sessions.lock_state();
        if matches!(&*state, SessionState::Stopping(id) if id == &self.instance_id) {
            *state = SessionState::Active(self.instance_id.clone(), launch);
        }
    }
}

async fn stop_game_keep_server_on_sessions(
    sessions: &SessionManager,
) -> Result<SessionView, SessionCommandError> {
    sessions.reap_exited_game().await;
    let (instance_id, launch) = {
        let mut state = sessions.lock_state();
        let instance_id = match &mut *state {
            SessionState::Starting(_) => {
                return Err(SessionCommandError::new(
                    "session_starting",
                    "The OpenWF session is still starting. Wait until the game is running before stopping it.",
                    true,
                ));
            }
            SessionState::Stopping(_) => {
                return Err(SessionCommandError::new(
                    "session_stopping",
                    "The OpenWF session is already stopping. Wait until it finishes.",
                    true,
                ));
            }
            SessionState::Idle => {
                return Err(SessionCommandError::new(
                    "session_not_running",
                    "There is no OpenWF session owned by this launcher to stop.",
                    false,
                ));
            }
            SessionState::Active(instance_id, launch) => {
                if !launch.server_managed() {
                    return Err(SessionCommandError::new(
                        "server_not_managed",
                        "This session is using an external server, so there is no local SpaceNinjaServer to keep running.",
                        false,
                    ));
                }
                if launch.game_pid().is_none() || !launch.is_running() {
                    return Err(SessionCommandError::new(
                        "game_not_running",
                        "There is no running game with a local SpaceNinjaServer in the current OpenWF session.",
                        false,
                    ));
                }
                instance_id.clone()
            }
        };
        let old = std::mem::replace(&mut *state, SessionState::Stopping(instance_id.clone()));
        match old {
            SessionState::Active(_, launch) => (instance_id, launch),
            _ => unreachable!("active state was checked above"),
        }
    };
    let mut guard = KeepServerStoppingGuard::new(sessions, instance_id, launch);
    let Some(launch) = guard.launch_mut() else {
        return Err(SessionCommandError::new(
            "session_state_changed",
            "The active OpenWF session could not be updated.",
            true,
        ));
    };
    launch
        .stop_game_and_keep_server()
        .await
        .map_err(launch_error_to_command)?;
    let launch = guard
        .disarm_and_take()
        .expect("stopping launch remains owned");
    let view = SessionView::from_launch(SERVER_ONLY_SESSION_ID, &launch);
    {
        let mut state = sessions.lock_state();
        debug_assert!(matches!(&*state, SessionState::Stopping(_)));
        *state = SessionState::Active(SERVER_ONLY_SESSION_ID.to_owned(), launch);
    }
    Ok(view)
}

#[tauri::command]
pub async fn stop_game_keep_server(
    app: AppHandle,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<SessionView, SessionCommandError> {
    let result = stop_game_keep_server_on_sessions(sessions.inner().as_ref()).await;
    if let Ok(view) = &result
        && let Some(server_pid) = view.server_pid
    {
        spawn_server_only_session_watcher(app, Arc::clone(sessions.inner()), server_pid);
    }
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure("stop_game_keep_server", error, &[]);
    }
    result
}

const BOOTSTRAPPER_WEBUI_PORT: u16 = 6155;

/// Build a browser URL from the closed set of supported local WebUIs. The web
/// view never supplies a host, scheme, or path.
pub(crate) fn webui_url(
    target: &str,
    server_http_port: u16,
) -> Result<String, SessionCommandError> {
    if server_http_port == 0 {
        return Err(SessionCommandError::new(
            "invalid_webui_port",
            "The local WebUI port must be between 1 and 65535.",
            false,
        ));
    }
    match target {
        "server" => Ok(format!("http://127.0.0.1:{server_http_port}/")),
        "bootstrapper" => Ok(format!("http://127.0.0.1:{BOOTSTRAPPER_WEBUI_PORT}/")),
        _ => Err(SessionCommandError::new(
            "invalid_webui_target",
            "Only the local Server WebUI and Bootstrapper UI can be opened.",
            false,
        )),
    }
}

fn ensure_server_webui_available(
    active_server_managed: Option<bool>,
) -> Result<(), SessionCommandError> {
    if active_server_managed == Some(false) {
        return Err(SessionCommandError::new(
            "server_webui_unavailable",
            "This session is using an external server, so the local Server WebUI cannot be opened from OpenWF.",
            false,
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn open_loopback_url_in_browser(url: &str) -> Result<(), SessionCommandError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let verb = wide(OsStr::new("open"));
    let file = wide(OsStr::new(url));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        return Ok(());
    }
    let detail = unsafe {
        let last_error = GetLastError();
        std::io::Error::from_raw_os_error(last_error as i32).to_string()
    };
    Err(SessionCommandError {
        code: "webui_open_failed".to_owned(),
        message: format!("Windows couldn’t open {url} in your default browser."),
        detail: Some(detail),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

#[cfg(not(windows))]
fn open_loopback_url_in_browser(_url: &str) -> Result<(), SessionCommandError> {
    Err(SessionCommandError::new(
        "webui_open_failed",
        "Opening a local WebUI in the default browser is supported on Windows only.",
        false,
    ))
}

/// Open a generated loopback WebUI address in the default browser. Only the
/// closed target set is accepted; arbitrary frontend URLs are never resolved.
#[tauri::command]
pub async fn open_local_webui(
    target: String,
    paths: State<'_, Arc<AppPaths>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<(), SessionCommandError> {
    if !matches!(target.as_str(), "server" | "bootstrapper") {
        return Err(SessionCommandError::new(
            "invalid_webui_target",
            "Only the local Server WebUI and Bootstrapper UI can be opened.",
            false,
        ));
    }
    let active_http_port = if target == "server" {
        sessions.reap_exited_game().await;
        ensure_server_webui_available(sessions.active_server_managed().await)?;
        sessions.owned_ports().await.map(|ports| ports.http)
    } else {
        None
    };
    let http_port = if target == "bootstrapper" {
        BOOTSTRAPPER_WEBUI_PORT
    } else {
        match active_http_port {
            Some(port) => port,
            None => {
                let root = paths.root();
                tokio::task::spawn_blocking(move || read_configured_http_port(&root))
                    .await
                    .map_err(|error| {
                        SessionCommandError::new(
                            "invalid_server_config",
                            format!("Reading the local server port stopped unexpectedly: {error}"),
                            true,
                        )
                    })?
                    .map_err(|error| {
                        SessionCommandError::new(
                            "invalid_server_config",
                            format!("The local Server WebUI port could not be read: {error}"),
                            false,
                        )
                    })?
            }
        }
    };
    let url = webui_url(&target, http_port)?;
    open_loopback_url_in_browser(&url)
}

/// Validate one installed game folder without modifying or opening anything.
pub(crate) fn resolve_instance_folder_for_open(
    root: &Path,
    instance_id: &str,
    needs_setup: bool,
) -> Result<PathBuf, SessionCommandError> {
    if needs_setup {
        return Err(SessionCommandError::new(
            "runtime_not_ready",
            "Finish setting up OpenWF in Settings before opening a game folder.",
            false,
        ));
    }
    validate_instance_id(instance_id)?;
    let layout = LauncherLayout::new(root);
    let games = layout.games_dir();
    match fs::symlink_metadata(&games) {
        Ok(metadata) if crate::file_ops::is_forbidden_link_reparse(&games, &metadata) => {
            return Err(SessionCommandError::new(
                "invalid_instance_id",
                "The launcher Games folder is not a normal directory.",
                false,
            ));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(SessionCommandError::new(
                "invalid_instance_id",
                "The launcher Games folder is not a normal directory.",
                false,
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SessionCommandError::new(
                "instance_not_found",
                "That game folder was not found in this launcher folder.",
                false,
            ));
        }
        Err(error) => {
            return Err(SessionCommandError::new(
                "instance_inspect_failed",
                format!("The Games folder could not be inspected: {error}"),
                true,
            ));
        }
    }
    let candidate = layout.game_dir(instance_id);
    let metadata = fs::symlink_metadata(&candidate).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SessionCommandError::new(
                "instance_not_found",
                "That game folder was not found in this launcher folder.",
                false,
            )
        } else {
            SessionCommandError::new(
                "instance_inspect_failed",
                format!("The game folder could not be inspected: {error}"),
                true,
            )
        }
    })?;
    if crate::file_ops::is_forbidden_link_reparse(&candidate, &metadata)
        || !metadata.file_type().is_dir()
        || candidate.parent() != Some(games.as_path())
    {
        return Err(SessionCommandError::new(
            "invalid_instance_id",
            "That game folder is not a normal directory.",
            false,
        ));
    }
    load_manifest(&candidate).map_err(|error| {
        SessionCommandError::new(
            "installed_manifest_invalid",
            format!("That game folder does not contain a valid installed build manifest: {error}"),
            false,
        )
    })?;
    Ok(candidate)
}

/// Open an installed build's folder in File Explorer. Read-only and allowed
/// while a session is running; the input is only a validated folder segment.
#[tauri::command]
pub async fn open_instance_folder(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
) -> Result<String, SessionCommandError> {
    let root = paths.root();
    let needs_setup = paths.needs_setup();
    let target = tokio::task::spawn_blocking(move || {
        resolve_instance_folder_for_open(&root, &instance_id, needs_setup)
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "instance_folder_task_failed",
            format!("Preparing the game folder stopped unexpectedly: {error}"),
            true,
        )
    })??;
    crate::config_service::open_folder_in_explorer(&target)?;
    Ok(target.to_string_lossy().into_owned())
}

/// A verified-cache install descriptor discovered under the launcher root.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallCandidate {
    pub catalog_id: String,
    pub version: String,
    pub source: &'static str,
}

fn resolve_cache_path(root: &Path, relative: &str) -> Result<PathBuf, SessionCommandError> {
    LauncherLayout::new(root)
        .resolve_cache_relative(relative)
        .map_err(|message| {
            SessionCommandError::new(
                "invalid_install_plan",
                format!(
                    "The prepared install plan contains an invalid cache-relative path: {message}"
                ),
                false,
            )
        })
}

fn resolve_root_path(root: &Path, relative: &str) -> Result<PathBuf, SessionCommandError> {
    LauncherLayout::new(root)
        .resolve_root_relative(relative)
        .map_err(|message| {
            SessionCommandError::new(
                "invalid_install_plan",
                format!("The prepared install plan contains an invalid launcher-relative path: {message}"),
                false,
            )
        })
}

fn load_install_plan(root: &Path, catalog_id: &str) -> Result<InstallPlan, SessionCommandError> {
    let storage_id = catalog_storage_id(catalog_id).map_err(|message| {
        SessionCommandError::new(
            "invalid_install_plan",
            format!("Invalid catalog build identifier: {message}"),
            false,
        )
    })?;
    let plans = LauncherLayout::new(root).plans_dir();
    let current_path = plans.join(format!("{storage_id}.json"));
    let (path, legacy_version) = if current_path.is_file() {
        (current_path, None)
    } else if let Some(version) = catalog_id.strip_prefix("patch:")
        && validate_instance_id(version).is_ok()
    {
        let legacy = plans.join(format!("{version}.json"));
        if legacy.is_file() {
            (legacy, Some(version.to_owned()))
        } else {
            return Err(SessionCommandError::new(
                "install_plan_not_found",
                "No prepared cache plan exists for that build.",
                false,
            ));
        }
    } else {
        return Err(SessionCommandError::new(
            "install_plan_not_found",
            "No prepared cache plan exists for that build.",
            false,
        ));
    };
    let bytes = fs::read(&path).map_err(|_| {
        SessionCommandError::new(
            "install_plan_not_found",
            "No prepared cache plan exists for that build.",
            false,
        )
    })?;
    let mut plan: InstallPlan = serde_json::from_slice(&bytes).map_err(|error| {
        SessionCommandError::new(
            "invalid_install_plan",
            format!("The prepared install plan is not valid: {error}"),
            false,
        )
    })?;
    if let Some(ref legacy_version) = legacy_version {
        if plan.target_version != *legacy_version {
            return Err(SessionCommandError::new(
                "invalid_install_plan",
                "The legacy install plan filename does not match its target version.",
                false,
            ));
        }
        if !plan.catalog_id.is_empty() && plan.catalog_id != catalog_id {
            return Err(SessionCommandError::new(
                "invalid_install_plan",
                "The legacy install plan belongs to a different catalog row.",
                false,
            ));
        }
        plan.catalog_id = catalog_id.to_owned();
    } else if plan.catalog_id != catalog_id {
        return Err(SessionCommandError::new(
            "invalid_install_plan",
            "The prepared install plan belongs to a different catalog row.",
            false,
        ));
    }
    if plan.schema_version != INSTALL_PLAN_SCHEMA_VERSION {
        return Err(SessionCommandError::new(
            "invalid_install_plan",
            "The prepared install plan schema is not supported.",
            false,
        ));
    }
    if legacy_version.is_some() {
        let capabilities =
            openwf_core::recipes::capabilities_for_game_version(&plan.target_version);
        match crate::legacy_fixes::required_bootstrapper_dll(&plan.catalog_id, &plan.target_version)
        {
            Ok(Some(dll)) => {
                // M2 always wrote the cached source path into bootstrapperDll
                // and installed dwmapi.dll. Normalize both from the same
                // registry/capability rule new plans use.
                plan.bootstrapper_dll = Some(dll);
            }
            Ok(None) => {
                plan.bootstrapper_dll = None;
                plan.bootstrapper_source = None;
                plan.bootstrapper_sha256 = None;
            }
            Err(message) => {
                return Err(SessionCommandError::new(
                    "invalid_install_plan",
                    format!("The legacy install plan has an invalid target: {message}"),
                    false,
                ));
            }
        }
        if capabilities.sideload_required != Some(true) {
            // M2 plans always pinned Sideloadify even when it has no effect on
            // an older target. Installation now skips it based on capabilities.
            plan.sideloadify_executable = None;
            plan.sideloadify_sha256 = None;
        }
    }
    plan.validate().map_err(|message| {
        SessionCommandError::new(
            "invalid_install_plan",
            format!("The prepared install plan is not valid: {message}"),
            false,
        )
    })?;
    Ok(plan)
}

fn scan_install_plans(root: &Path) -> Result<Vec<InstallCandidate>, SessionCommandError> {
    let directory = LauncherLayout::new(root).plans_dir();
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SessionCommandError::new(
                "install_plan_scan_failed",
                format!("The prepared cache plans could not be read: {error}"),
                true,
            ));
        }
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        if entry.path().extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(plan) = serde_json::from_slice::<InstallPlan>(&bytes) else {
            continue;
        };
        let catalog_id = if plan.catalog_id.is_empty() {
            if validate_instance_id(stem).is_err() || plan.target_version != stem {
                continue;
            }
            format!("patch:{stem}")
        } else {
            if catalog_storage_id(&plan.catalog_id).ok().as_deref() != Some(stem) {
                continue;
            }
            plan.catalog_id.clone()
        };
        let Ok(validated) = load_install_plan(root, &catalog_id) else {
            continue;
        };
        if candidates
            .iter()
            .any(|candidate: &InstallCandidate| candidate.catalog_id == catalog_id)
        {
            continue;
        }
        candidates.push(InstallCandidate {
            catalog_id,
            version: validated.target_version,
            source: "verifiedCache",
        });
    }
    candidates.sort_by(|left, right| {
        left.version
            .cmp(&right.version)
            .then_with(|| left.catalog_id.cmp(&right.catalog_id))
    });
    Ok(candidates)
}

#[tauri::command]
pub async fn list_install_plans(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<Vec<InstallCandidate>, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || scan_install_plans(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "install_plan_scan_failed",
                format!("Scanning prepared cache plans stopped unexpectedly: {error}"),
                true,
            )
        })?
}

#[derive(Debug)]
struct JobInstallObserver(Arc<JobHandle>);

impl InstallObserver for JobInstallObserver {
    fn report(&self, progress: InstallProgress) {
        self.0.update(
            progress.phase,
            progress.message,
            progress.bytes_done,
            progress.bytes_total,
        );
    }

    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Start an observable install job and return immediately. The UI polls
/// `get_job` for phase/byte updates and can call `cancel_job` at any time.
#[tauri::command]
pub async fn start_install(
    catalog_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
) -> Result<JobView, SessionCommandError> {
    start_install_with(paths.inner(), jobs.inner(), catalog_id).await
}

async fn start_install_with(
    paths: &Arc<AppPaths>,
    jobs: &Arc<JobManager>,
    catalog_id: String,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "installing a build")?;
    let request = prepare_install_request(&paths.root(), &catalog_id)?;
    let Some(job) = jobs.try_create_exclusive(
        "install",
        &request.target_version,
        Some(&request.catalog_id),
        true,
    ) else {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Another preparation or installation is already running.",
            false,
        ));
    };
    let handle = job.clone();
    let paths = Arc::clone(paths);
    tauri::async_runtime::spawn(async move {
        handle.update("starting", "Starting verified installation", None, None);
        let worker = handle.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let observer = JobInstallObserver(worker);
            install_cached_build_with(&request, &observer)
        })
        .await;
        match outcome {
            Ok(Ok(receipt)) => {
                finish_successful_install(&paths, &handle, receipt).await;
            }
            Ok(Err(_cancelled)) if handle.is_cancelled() => handle.finish_interrupted(),
            Ok(Err(InstallError::InsufficientDiskSpace(shortfall))) => handle.fail(JobError {
                code: "insufficient_disk_space".to_owned(),
                message: shortfall.message().to_owned(),
                detail: shortfall.detail.clone(),
                retryable: true,
            }),
            Ok(Err(error)) => handle.fail(JobError {
                code: "install_failed".to_owned(),
                message: format!("The verified cache could not be installed: {error}"),
                detail: None,
                retryable: true,
            }),
            Err(error) => handle.fail(JobError {
                code: "install_worker_failed".to_owned(),
                message: format!("The install worker stopped unexpectedly: {error}"),
                detail: None,
                retryable: true,
            }),
        }
    });
    Ok(job.view())
}

const CACHE_CLEANUP_PHASE: &str = "cleaning";
const CACHE_CLEANUP_MESSAGE: &str = "Cleaning up downloaded cache files";

struct CacheCleanupWarning {
    event: &'static str,
    stage: &'static str,
    code: String,
    message: String,
}

/// Finalize a committed install while its job still owns the lifecycle gate.
/// Cleanup is best-effort for the cache only: an error is logged and the
/// already verified build is still reported as installed.
async fn finish_successful_install(
    paths: &Arc<AppPaths>,
    handle: &Arc<JobHandle>,
    receipt: InstallReceipt,
) {
    finish_successful_install_with_log(paths, handle, receipt, crate::launcher_log::process_log())
        .await;
}

async fn finish_successful_install_with_log(
    paths: &Arc<AppPaths>,
    handle: &Arc<JobHandle>,
    receipt: InstallReceipt,
    log: Option<&crate::launcher_log::LauncherLog>,
) {
    let result = serde_json::to_value(&receipt).unwrap_or(serde_json::Value::Null);
    let root = paths.root();
    let catalog_id = receipt.catalog_id.clone();
    let target_version = receipt.target_version.clone();
    let phase_handle = Arc::clone(handle);
    let cleanup_catalog_id = catalog_id.clone();
    let cleanup = tokio::task::spawn_blocking(move || {
        let preferences = load_preferences(&root).map_err(|error| CacheCleanupWarning {
            event: "install.cache_cleanup_skipped",
            stage: "preferences",
            code: error.code.to_owned(),
            message: error.message,
        })?;
        phase_handle.update(CACHE_CLEANUP_PHASE, CACHE_CLEANUP_MESSAGE, None, None);
        cleanup_installed_build_cache(
            &root,
            &cleanup_catalog_id,
            &target_version,
            preferences.keep_download_cache,
        )
        .map(Some)
        .map_err(|error| CacheCleanupWarning {
            event: "install.cache_cleanup_failed",
            stage: "cleanup",
            code: error.code,
            message: error.message,
        })
    })
    .await;
    let warning = match cleanup {
        Ok(Ok(_)) => None,
        Ok(Err(warning)) => Some(warning),
        Err(error) => Some(CacheCleanupWarning {
            event: "install.cache_cleanup_failed",
            stage: "cleanup_worker",
            code: "cache_cleanup_worker_failed".to_owned(),
            message: format!("Automatic cache cleanup stopped unexpectedly: {error}"),
        }),
    };
    if let (Some(log), Some(warning)) = (log, warning) {
        let _ = log.record(
            "WARN",
            warning.event,
            &[
                ("catalog_id", catalog_id.as_str()),
                ("stage", warning.stage),
                ("error.code", warning.code.as_str()),
                ("error.message", warning.message.as_str()),
            ],
        );
    }
    handle.succeed(result, "Verified build installed");
}

fn prepare_install_request(
    root: &Path,
    catalog_id: &str,
) -> Result<CachedBuildInstall, SessionCommandError> {
    let plan = load_install_plan(root, catalog_id)?;
    let layout = LauncherLayout::new(root);
    let instance_id =
        crate::layout::choose_build_folder_name(root, &plan.catalog_id, &plan.target_version)
            .map_err(|error| match error {
                crate::layout::BuildFolderNameError::AlreadyInstalled { .. } => {
                    SessionCommandError::new(
                        "build_already_installed",
                        "That build is already present in this launcher folder.",
                        false,
                    )
                }
                other => SessionCommandError::new("invalid_instance_id", other.to_string(), false),
            })?;
    let final_directory = layout.game_dir(&instance_id);
    if final_directory.exists() {
        return Err(SessionCommandError::new(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ));
    }
    let operation_id =
        build_install_operation_id(&instance_id, chrono::Utc::now().timestamp_millis());
    let sideloadify_executable = plan
        .sideloadify_executable
        .as_deref()
        .map(|path| resolve_root_path(root, path))
        .transpose()?;
    let sideloadify_sha256 = plan.sideloadify_sha256.clone();
    if sideloadify_executable.is_some() != sideloadify_sha256.is_some() {
        return Err(SessionCommandError::new(
            "invalid_install_plan",
            "The plan's Sideloadify executable and digest must be supplied together.",
            false,
        ));
    }
    let (bootstrapper_source, bootstrapper_sha256) = match plan.bootstrapper_dll.as_deref() {
        Some(_) => {
            let toolchain = crate::toolchain::load_toolchain_policy().map_err(|error| {
                SessionCommandError::new(
                    "invalid_install_plan",
                    format!("The bundled setup-tool policy is invalid: {error}"),
                    false,
                )
            })?;
            let resolved =
                crate::bootstrapper_updates::resolve_cached_bootstrapper(root, &toolchain)
                    .map_err(|error| {
                        SessionCommandError::new(
                            "install_bootstrapper_invalid",
                            format!("The active cached Bootstrapper DLL is unavailable: {error}"),
                            true,
                        )
                    })?;
            (Some(resolved.path), Some(resolved.sha256))
        }
        None => (None, None),
    };
    let legacy_fixes = plan
        .legacy_fixes
        .iter()
        .map(
            |fix| -> Result<crate::legacy_fixes::CachedLegacyFix, SessionCommandError> {
                Ok(crate::legacy_fixes::CachedLegacyFix {
                    id: fix.id.clone(),
                    sha256: fix.sha256.clone(),
                    archive: fix
                        .archive_source
                        .as_deref()
                        .map(|path| resolve_cache_path(root, path))
                        .transpose()?,
                    directory: fix
                        .tree_source
                        .as_deref()
                        .map(|path| resolve_cache_path(root, path))
                        .transpose()?,
                    size_bytes: fix.size_bytes,
                    destination: fix.destination.clone(),
                })
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    Ok(CachedBuildInstall {
        app_root: root.to_owned(),
        work_directory: layout.work_install_dir(&operation_id),
        operation_id,
        catalog_id: plan.catalog_id,
        target_version: plan.target_version,
        base_directory: resolve_cache_path(root, &plan.base_directory)?,
        patch_archive: plan
            .patch_archive
            .as_deref()
            .map(|path| resolve_cache_path(root, path))
            .transpose()?,
        archive_sha256: plan.archive_sha256,
        seven_zip_executable: plan
            .seven_zip_executable
            .as_deref()
            .map(|path| resolve_root_path(root, path))
            .transpose()?,
        sideloadify_executable,
        sideloadify_sha256,
        bootstrapper_source,
        bootstrapper_dll: plan.bootstrapper_dll,
        bootstrapper_sha256,
        patched_executable_sha256: plan.patched_executable_sha256,
        sideloadified_executable_sha256: plan.sideloadified_executable_sha256,
        payload_extractor: plan.payload_extractor,
        wimlib_executable: plan
            .wimlib_executable
            .as_deref()
            .map(|path| resolve_root_path(root, path))
            .transpose()?,
        wimlib_sha256: plan.wimlib_sha256,
        cached_wim_container: plan
            .cached_wim_container
            .as_deref()
            .map(|path| resolve_cache_path(root, path))
            .transpose()?,
        cached_wim_sha256: plan.cached_wim_sha256,
        legacy_fixes,
        final_directory,
    })
}

/// Build a journal-safe identifier from a storage key that may contain dots.
///
/// Catalog keys remain readable in the instance folder, but operation journal
/// names accept only ASCII letters, digits, hyphens and underscores. The
/// timestamp suffix stays intact so the complete identifier never exceeds the
/// journal's 128-character limit.
fn build_install_operation_id(instance_id: &str, timestamp_ms: i64) -> String {
    const PREFIX: &str = "install-";
    const MAX_LENGTH: usize = 128;
    let sanitized: String = instance_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = if sanitized.is_empty() {
        "build".to_owned()
    } else {
        sanitized
    };
    let timestamp = timestamp_ms.to_string();
    let available = MAX_LENGTH
        .saturating_sub(PREFIX.len())
        .saturating_sub(1)
        .saturating_sub(timestamp.len());
    let prefix: String = sanitized.chars().take(available).collect();
    format!("{PREFIX}{prefix}-{timestamp}")
}

#[cfg(test)]
mod tests {
    use super::{
        AppPaths, InstallReceipt, SessionManager, SessionState, authorize_manifest_launch,
        build_install_operation_id, ensure_launch_ports_available, ensure_server_webui_available,
        launch_error_to_command, launch_preflight, load_install_plan, missing_prerequisites_error,
        prepare_install_request, record_manifest_launch, remove_instance_permanently,
        resolve_cache_path, resolve_instance_folder_for_open, stop_active_session,
        validate_instance_id, webui_url,
    };
    use crate::jobs::JobManager;
    use crate::launch_service::{
        test_attached_game_launch, test_client_only_launch, test_managed_launch,
        test_server_only_launch, test_server_only_launch_with_viewer,
    };
    use sha2::{Digest, Sha256};
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;

    /// Tests that drive a real exclusive install job share the process-wide
    /// maintenance lock. Keep them from overlapping the gate-refusal test.
    static MAINTENANCE_TEST_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn write_active_bootstrapper(root: &std::path::Path, version: &str, bytes: &[u8]) -> String {
        let path = crate::layout::LauncherLayout::new(root).bootstrapper_dll();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let sha = crate::install_service::sha256_file(&path).unwrap();
        crate::bootstrapper_updates::save_state_for_test(
            root,
            &crate::bootstrapper_updates::BootstrapperState {
                schema_version: 1,
                version: version.to_owned(),
                sha256: sha.clone(),
                hotfix: String::new(),
                hotfix_sha256: String::new(),
                updated_at: "2026-12-23T00:00:00Z".to_owned(),
                last_check: None,
            },
        )
        .unwrap();
        sha
    }

    #[test]
    fn instance_ids_are_single_safe_filenames() {
        for bad in ["", ".", "..", "../instance", "a/b", "a\\b", "44 1", "café"] {
            assert!(validate_instance_id(bad).is_err(), "{bad}");
        }
        for good in ["44.1.4.1", "build-test_1"] {
            assert!(validate_instance_id(good).is_ok(), "{good}");
        }
    }

    #[tokio::test]
    async fn launch_gate_refuses_active_jobs_and_held_maintenance_lock() {
        let jobs = crate::jobs::JobManager::new();
        let job = jobs.create("prepare", "44.1.4.1");
        let job_error = super::ensure_launch_not_blocked(jobs.has_active())
            .expect_err("active job must block launch");
        assert_eq!(job_error.code, "launch_jobs_active");
        job.succeed(serde_json::json!({}), "done");
        assert!(!jobs.has_active());

        let guard = crate::update_service::MAINTENANCE_LOCK.lock().await;
        let maintenance_error = super::ensure_launch_not_blocked(false)
            .expect_err("held maintenance lock must block launch");
        assert_eq!(maintenance_error.code, "launch_maintenance_busy");
        drop(guard);
        super::ensure_launch_not_blocked(false).expect("idle launch gate is open");
    }

    #[test]
    fn runtime_preflight_names_exact_missing_packages_and_dlls() {
        let status = crate::vc_redist::WindowsPrerequisiteStatus {
            installed: false,
            missing: vec![crate::vc_redist::MissingPrerequisite {
                id: crate::vc_redist::PrerequisiteId::Vc11X64,
                name: "Visual C++ 2012 (x64)".to_owned(),
                missing_dlls: vec!["msvcp110.dll".to_owned(), "msvcr110.dll".to_owned()],
                needed_by: vec!["16.0.2".to_owned()],
            }],
            builds: Vec::new(),
            scan_warnings: Vec::new(),
        };
        let preflight = missing_prerequisites_error(&status);
        assert_eq!(preflight.code, "vc_redist_missing");
        assert!(preflight.message.contains("Visual C++ 2012 (x64)"));
        assert!(preflight.message.contains("msvcp110.dll, msvcr110.dll"));
        assert!(preflight.message.contains("16.0.2"));
        assert_eq!(
            preflight.missing_prerequisites.as_deref(),
            Some(status.missing.as_slice())
        );
        assert!(preflight.retryable);
        assert!(!preflight.requires_elevation);

        let classified = launch_error_to_command(crate::launch_service::classify_server_exit(
            Some(1),
            "Error: mongod exited with 3221225781",
        ));
        assert_eq!(classified.code, "vc_redist_missing");
        assert_eq!(
            classified.message,
            crate::vc_redist::VC_REDIST_REQUIRED_MESSAGE
        );
        assert!(classified.missing_prerequisites.is_none());
        assert!(classified.retryable);

        let ordinary = launch_error_to_command(crate::launch_service::classify_server_exit(
            Some(1),
            "Error: port already used",
        ));
        assert_eq!(ordinary.code, "server_exited");
        assert_eq!(
            ordinary.message,
            "SpaceNinjaServer exited unexpectedly (exit code 1): Error: port already used"
        );
        assert!(!ordinary.message.contains("Some("));
    }

    #[test]
    fn webui_urls_are_strict_loopback_and_reject_unknown_targets() {
        assert_eq!(
            webui_url("server", 80).expect("default server URL"),
            "http://127.0.0.1:80/"
        );
        assert_eq!(
            webui_url("server", 18080).expect("configured server URL"),
            "http://127.0.0.1:18080/"
        );
        assert_eq!(
            webui_url("bootstrapper", 18080).expect("Bootstrapper URL"),
            "http://127.0.0.1:6155/"
        );
        assert_eq!(
            webui_url("server", 0).unwrap_err().code,
            "invalid_webui_port"
        );
        assert_eq!(
            webui_url("bootstrapper", 0).unwrap_err().code,
            "invalid_webui_port"
        );
        for bad in [
            "",
            "http://127.0.0.1:6155/",
            "https://example.com/",
            "../server",
            "server/",
            "SERVER",
            " server",
            "server ",
            "bootstrap",
            "localhost",
        ] {
            assert_eq!(
                webui_url(bad, 80).unwrap_err().code,
                "invalid_webui_target",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn launch_preflight_returns_structured_verified_suggestion_for_an_occupied_port() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();
        let free_listener =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut free_port = free_listener.local_addr().unwrap().port();
        drop(free_listener);
        while free_port == occupied_port {
            let again = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            free_port = again.local_addr().unwrap().port();
        }
        std::fs::create_dir_all(root.join("OpenWF-Core/ServerData")).unwrap();
        let config_path = root.join("OpenWF-Core/ServerData/config.json");
        let original =
            format!(r#"{{"httpPort":{occupied_port},"httpsPort":{free_port},"manual":"keep"}}"#);
        std::fs::write(&config_path, &original).unwrap();

        let error = ensure_launch_ports_available(root).expect_err("occupied HTTP port");
        assert_eq!(error.code, "server_port_in_use");
        assert!(error.message.contains(&occupied_port.to_string()));
        let conflict = error.port_conflict.expect("structured port conflict");
        assert_eq!(conflict.http.port, occupied_port);
        assert_eq!(
            conflict.http.state,
            crate::server_ports::PortState::Occupied
        );
        assert!(
            conflict.suggested.is_some(),
            "a verified alternate pair is included"
        );
        assert!(conflict.suggested.unwrap().http_port != occupied_port);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    }

    #[test]
    fn server_webui_port_reads_config_without_creating_it_and_defaults_to_80() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            crate::server_data::read_configured_http_port(root.path()).unwrap(),
            80
        );
        let data = root.path().join("OpenWF-Core/ServerData");
        std::fs::create_dir_all(&data).unwrap();
        let config = data.join("config.json");
        std::fs::write(&config, r#"{"httpPort":18081}"#).unwrap();
        assert_eq!(
            crate::server_data::read_configured_http_port(root.path()).unwrap(),
            18081
        );
        std::fs::write(&config, r#"{"httpPort":0}"#).unwrap();
        assert!(crate::server_data::read_configured_http_port(root.path()).is_err());
        std::fs::write(&config, "not json").unwrap();
        assert!(crate::server_data::read_configured_http_port(root.path()).is_err());
    }

    #[test]
    fn cache_plan_paths_cannot_escape_the_launcher_cache() {
        let root = std::path::Path::new(r"E:\Launcher");
        assert_eq!(
            resolve_cache_path(root, r"patch\44.1.x.7z").unwrap(),
            root.join("Launcher/cache").join("patch").join("44.1.x.7z")
        );
        for bad in [
            r"..\outside",
            r"C:\Windows\System32\cmd.exe",
            r"patch\..\outside",
            "",
        ] {
            assert!(resolve_cache_path(root, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn uninstalling_a_build_permanently_deletes_it_without_creating_trash_and_preserves_other_data()
    {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let instance = root.join("Games").join("44.1.4.1");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"test game copy").unwrap();
        let profile = root.join("OpenWF-Core/ServerData").join("database");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("player.wt"), b"authoritative profile bytes").unwrap();
        let runtime = root.join("OpenWF-Core/SpaceNinjaServer");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("server-marker"), b"runtime stays").unwrap();

        let receipt = remove_instance_permanently(root, "44.1.4.1").expect("permanent removal");
        assert_eq!(receipt.version, "44.1.4.1");
        assert!(!instance.exists());
        assert_eq!(
            std::path::PathBuf::from(&receipt.removed_from),
            root.join("Games").join("44.1.4.1")
        );
        assert!(!root.join("trash").exists());
        assert_eq!(
            std::fs::read(profile.join("player.wt")).unwrap(),
            b"authoritative profile bytes"
        );
        assert_eq!(
            std::fs::read(runtime.join("server-marker")).unwrap(),
            b"runtime stays"
        );
        assert!(profile.join("player.wt").is_file());
    }

    #[test]
    fn uninstalling_a_build_removes_only_its_mod_loadout_and_preserves_the_library() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        let instance = layout.games_dir().join("44.1.4.1");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"test game copy").unwrap();
        let loadouts = layout.mods_loadouts_dir();
        std::fs::create_dir_all(&loadouts).unwrap();
        let stale_loadout = loadouts.join("44.1.4.1.json");
        std::fs::write(
            &stale_loadout,
            br#"{"enabledModIds":["patch-one"],"autoStartScriptIds":["script-one"]}"#,
        )
        .unwrap();
        let other_loadout = loadouts.join("41.0.7.json");
        std::fs::write(&other_loadout, b"other build loadout").unwrap();
        let library = layout.mods_library_file();
        std::fs::write(&library, b"mod library stays").unwrap();
        let item = layout.mods_items_dir().join("patch-one").join("Patch.txt");
        std::fs::create_dir_all(item.parent().unwrap()).unwrap();
        std::fs::write(&item, b"mod item stays").unwrap();

        remove_instance_permanently(root, "44.1.4.1").expect("permanent removal");

        assert!(!stale_loadout.exists());
        assert_eq!(
            std::fs::read(&other_loadout).unwrap(),
            b"other build loadout"
        );
        assert_eq!(std::fs::read(&library).unwrap(), b"mod library stays");
        assert_eq!(std::fs::read(&item).unwrap(), b"mod item stays");
        std::fs::create_dir_all(&instance).unwrap();
        assert!(
            !stale_loadout.exists(),
            "reusing the same Games folder name must start without stale toggles"
        );
    }

    #[test]
    fn uninstalling_a_build_rejects_unsafe_ids_and_missing_targets_without_touching_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let profile = root.join("OpenWF-Core/ServerData").join("database");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("player.wt"), b"keep").unwrap();
        for bad in [
            "",
            "..",
            "../server-data",
            "44.1.4.1\\..\\..\\server-data",
            "does-not-exist",
        ] {
            let error = remove_instance_permanently(root, bad).expect_err("unsafe or absent");
            assert!(
                matches!(
                    error.code.as_str(),
                    "invalid_instance_id" | "build_not_installed"
                ),
                "{bad}: {}",
                error.code
            );
        }
        assert_eq!(std::fs::read(profile.join("player.wt")).unwrap(), b"keep");
    }

    #[test]
    fn legacy_m2_plan_is_normalized_to_a_stable_id_storage_key() {
        let root = tempfile::tempdir().unwrap();
        let plans = root.path().join("Launcher/cache").join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let legacy = serde_json::json!({
            "schemaVersion": 1,
            "targetVersion": "44.1.4.1",
            "baseDirectory": "bases\\230411-3355344869077358827",
            "patchArchive": "patch-download\\44.1.x.7z",
            "archiveSha256": "c".repeat(64),
            "sevenZipExecutable": "tools\\7z\\7z.exe",
            "sideloadifyExecutable": "tools\\sideloadify\\sideloadify-cli.exe",
            "sideloadifySha256": "d".repeat(64),
            "bootstrapperDll": "tools\\bootstrapper\\dwmapi.dll",
            "bootstrapperSha256": "e".repeat(64),
            "patchedExecutableSha256": "a".repeat(64),
            "sideloadifiedExecutableSha256": "b".repeat(64),
            "payloadExtractor": "directory7z"
        });
        std::fs::write(
            plans.join("44.1.4.1.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let plan = load_install_plan(root.path(), "patch:44.1.4.1").expect("legacy plan loads");
        assert_eq!(plan.catalog_id, "patch:44.1.4.1");
        assert_eq!(plan.target_version, "44.1.4.1");
        assert_eq!(plan.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(
            plan.bootstrapper_source.as_deref(),
            Some("tools\\bootstrapper\\dwmapi.dll")
        );
        assert_eq!(
            plan.payload_extractor,
            crate::install_service::PayloadExtractor::Directory7z
        );

        write_active_bootstrapper(root.path(), "0.14.3", b"synthetic dynamic bootstrapper");
        let request = prepare_install_request(root.path(), "patch:44.1.4.1")
            .expect("legacy plan maps to a safe new instance folder");
        assert_eq!(request.catalog_id, "patch:44.1.4.1");
        assert_eq!(request.target_version, "44.1.4.1");
        assert_eq!(request.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(
            request.bootstrapper_source,
            Some(crate::layout::LauncherLayout::new(root.path()).bootstrapper_dll())
        );
        assert_eq!(
            request.final_directory,
            root.path().join("Games").join("44.1.4.1")
        );
        assert!(request.patch_archive.is_some());
        assert!(request.sideloadify_executable.is_some());

        let new_path =
            crate::install_service::write_install_plan(&root.path().join("Launcher/cache"), &plan)
                .expect("normalized plan writes under stable id");
        assert_eq!(new_path.file_name().unwrap(), "patch-44.1.4.1.json");
        let loaded_new = load_install_plan(root.path(), "patch:44.1.4.1").expect("new path wins");
        assert_eq!(loaded_new.catalog_id, "patch:44.1.4.1");
        assert_ne!(new_path, plans.join("44.1.4.1.json"));
    }

    #[test]
    fn player_data_tracking_receives_the_numeric_game_version_not_catalog_or_folder_ids() {
        let root = tempfile::tempdir().unwrap();
        let manifest = crate::installed_manifest::InstalledManifest {
            schema_version: 1,
            catalog_id: "steam:8839989774604564585".to_owned(),
            target_version: "25.7.0".to_owned(),
            sideload_required: false,
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            executable_name: "Warframe.x64.exe".to_owned(),
            supported_languages: Vec::new(),
            supported_graphics_drivers: Vec::new(),
            install_kind: "catalogInstall".to_owned(),
            operation_id: "older-steam".to_owned(),
            archive_sha256: String::new(),
            applied_legacy_fixes: Vec::new(),
            applied_optional_patches: Vec::new(),
            files: Vec::new(),
        };
        assert!(
            authorize_manifest_launch(root.path(), &manifest, None)
                .expect("numeric first launch is valid")
                .is_none()
        );
        record_manifest_launch(root.path(), &manifest).expect("numeric version records");
        let compatibility = crate::player_data::get_compatibility(root.path(), "25.7.0")
            .expect("numeric compatibility lookup");
        assert_eq!(compatibility.version, "25.7.0");
        assert_eq!(
            compatibility.relation,
            crate::player_data::VersionRelation::Same
        );
    }

    #[test]
    fn legacy_m2_plan_for_an_older_steam_row_is_migrated_to_wtsapi_without_sideload() {
        let root = tempfile::tempdir().unwrap();
        let plans = root.path().join("Launcher/cache").join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let legacy = serde_json::json!({
            "schemaVersion": 1,
            "targetVersion": "28.9.9",
            "baseDirectory": "bases\\230411-123456789",
            "patchArchive": "patch-download\\legacy.7z",
            "archiveSha256": "c".repeat(64),
            "sevenZipExecutable": "tools\\7z\\7z.exe",
            "sideloadifyExecutable": "tools\\sideloadify\\sideloadify-cli.exe",
            "sideloadifySha256": "d".repeat(64),
            "bootstrapperDll": "tools\\bootstrapper\\dwmapi.dll",
            "bootstrapperSha256": "e".repeat(64),
            "patchedExecutableSha256": "a".repeat(64),
            "sideloadifiedExecutableSha256": "a".repeat(64),
            "payloadExtractor": "directory7z"
        });
        std::fs::write(
            plans.join("28.9.9.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let plan = load_install_plan(root.path(), "patch:28.9.9").expect("legacy plan loads");
        assert_eq!(plan.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(plan.sideloadify_executable.is_none());
        assert!(plan.sideloadify_sha256.is_none());
        write_active_bootstrapper(root.path(), "0.14.3", b"synthetic dynamic bootstrapper");
        let request = prepare_install_request(root.path(), "patch:28.9.9").unwrap();
        assert_eq!(request.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert!(
            request
                .bootstrapper_source
                .as_deref()
                .expect("legacy Bootstrapper source")
                .ends_with("dwmapi.dll")
        );
        assert!(request.sideloadify_executable.is_none());
        assert!(request.patch_archive.is_some());
    }

    fn synthetic_patch_plan(
        catalog_id: &str,
        target_version: &str,
        payload_extractor: crate::install_service::PayloadExtractor,
    ) -> crate::install_service::InstallPlan {
        let capabilities = openwf_core::recipes::capabilities_for_game_version(target_version);
        let sideload_required = capabilities.sideload_required == Some(true);
        crate::install_service::InstallPlan {
            schema_version: crate::install_service::INSTALL_PLAN_SCHEMA_VERSION,
            catalog_id: catalog_id.to_owned(),
            target_version: target_version.to_owned(),
            bootstrapper_dll: Some(
                capabilities
                    .bootstrapper_dll
                    .expect("synthetic target has a Bootstrapper rule")
                    .file_name()
                    .to_owned(),
            ),
            bootstrapper_source: Some("OpenWF-Core\\Bootstrapper\\dwmapi.dll".to_owned()),
            base_directory: "bases\\230411-123456789".to_owned(),
            patch_archive: (payload_extractor
                != crate::install_service::PayloadExtractor::SteamBase)
                .then(|| "patches\\synthetic.7z".to_owned()),
            archive_sha256: (payload_extractor
                != crate::install_service::PayloadExtractor::SteamBase)
                .then(|| "c".repeat(64)),
            seven_zip_executable: (payload_extractor
                != crate::install_service::PayloadExtractor::SteamBase)
                .then(|| "Launcher\\tools\\7z\\7z.exe".to_owned()),
            sideloadify_executable: sideload_required
                .then(|| "Launcher\\tools\\sideloadify\\sideloadify-cli.exe".to_owned()),
            sideloadify_sha256: sideload_required.then(|| "d".repeat(64)),
            bootstrapper_sha256: Some("e".repeat(64)),
            patched_executable_sha256: "a".repeat(64),
            sideloadified_executable_sha256: if sideload_required {
                "b".repeat(64)
            } else {
                "a".repeat(64)
            },
            payload_extractor,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
        }
    }

    #[test]
    fn dotted_and_overlong_patch_ids_produce_valid_install_operation_ids() {
        let overlong = format!("patch:{}", "41074414".repeat(7));
        assert!(overlong.len() > 50);
        for (catalog_id, target_version) in [
            ("patch:41.0.7", "41.0.7"),
            ("patch:44.1.4.1", "44.1.4.1"),
            (overlong.as_str(), "41.0.7"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let plan = synthetic_patch_plan(
                catalog_id,
                target_version,
                crate::install_service::PayloadExtractor::Directory7z,
            );
            write_active_bootstrapper(root.path(), "0.14.3", b"synthetic dynamic bootstrapper");
            crate::install_service::write_install_plan(&root.path().join("Launcher/cache"), &plan)
                .expect("write synthetic patch plan");
            let request =
                prepare_install_request(root.path(), catalog_id).expect("prepared request");
            openwf_core::operations::validate_operation_id(&request.operation_id)
                .expect("install operation id is journal-safe");
            assert!(request.operation_id.len() <= 128);
            assert!(request.operation_id.starts_with("install-"));
            assert!(
                request
                    .operation_id
                    .rsplit_once('-')
                    .expect("timestamp suffix")
                    .1
                    .parse::<i64>()
                    .is_ok()
            );
        }
    }

    #[test]
    fn install_operation_id_sanitizes_prefix_and_preserves_the_timestamp() {
        assert_eq!(
            build_install_operation_id("patch-41.0.7", 1_700_000_000_000),
            "install-patch-41_0_7-1700000000000"
        );
        assert_eq!(
            build_install_operation_id("already-s_afe", -1),
            "install-already-s_afe--1"
        );
        assert_eq!(build_install_operation_id("", 42), "install-build-42");
        let overlong = build_install_operation_id(&"x.y".repeat(80), i64::MIN);
        assert_eq!(overlong.len(), 128);
        assert!(overlong.ends_with(&format!("-{}", i64::MIN)));
        assert!(openwf_core::operations::validate_operation_id(&overlong).is_ok());
    }

    #[test]
    fn synthetic_install_from_a_dotted_patch_request_succeeds_end_to_end() {
        let root = tempfile::tempdir().unwrap();
        let app_root = root.path();
        let cache = app_root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-123456789");
        std::fs::create_dir_all(base.join("Content")).unwrap();
        std::fs::write(base.join("Warframe.x64.exe"), b"synthetic patch executable").unwrap();
        std::fs::write(base.join("Content").join("asset.bin"), b"synthetic asset").unwrap();
        let executable_sha =
            crate::install_service::sha256_file(&base.join("Warframe.x64.exe")).unwrap();
        let bootstrapper = crate::layout::LauncherLayout::new(app_root).bootstrapper_dll();
        std::fs::create_dir_all(bootstrapper.parent().unwrap()).unwrap();
        std::fs::write(&bootstrapper, b"synthetic pinned bootstrapper").unwrap();
        let bootstrapper_sha =
            write_active_bootstrapper(app_root, "0.14.3", b"synthetic pinned bootstrapper");
        let mut plan = synthetic_patch_plan(
            "patch:37.0.6",
            "37.0.6",
            crate::install_service::PayloadExtractor::SteamBase,
        );
        plan.bootstrapper_sha256 = Some(bootstrapper_sha);
        plan.patched_executable_sha256 = executable_sha.clone();
        plan.sideloadified_executable_sha256 = executable_sha;
        crate::install_service::write_install_plan(&cache, &plan).expect("write synthetic plan");

        let request = prepare_install_request(app_root, "patch:37.0.6")
            .expect("prepared dotted patch request");
        openwf_core::operations::validate_operation_id(&request.operation_id)
            .expect("valid operation id");
        let receipt = crate::install_service::install_cached_build(&request)
            .expect("synthetic install completes");
        assert_eq!(receipt.operation_id, request.operation_id);
        assert_eq!(receipt.catalog_id, "patch:37.0.6");
        assert!(request.final_directory.join("Warframe.x64.exe").is_file());
        assert_eq!(
            openwf_core::operations::OperationJournal::new(app_root)
                .load(&request.operation_id)
                .expect("install journal record")
                .phase,
            openwf_core::operations::OperationPhase::Ready
        );
    }

    fn process_listed(pid: u32) -> bool {
        let filter = format!("PID eq {pid}");
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }

    async fn spawn_synthetic_long_lived_process() -> tokio::process::Child {
        let mut command = tokio::process::Command::new("cmd");
        command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        command.spawn().expect("long-lived synthetic process")
    }

    fn spawn_synthetic_long_lived_game() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("long-lived synthetic game process")
    }

    async fn wait_until_process_exits(pid: u32) {
        for _ in 0..40 {
            if !process_listed(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!process_listed(pid), "process {pid} must exit");
    }

    #[test]
    fn standalone_server_launch_options_always_show_console() {
        let options = super::standalone_server_launch_options();
        assert!(options.show_server_console);
        assert!(options.start_local_server);
        assert!(!options.allow_missing_chat_server);
    }

    #[tokio::test]
    async fn normal_game_exit_reaps_owned_server_tree_and_clears_session_slot() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("short-lived synthetic game process");
        let game_pid = game.id();
        let mut server_command = tokio::process::Command::new("cmd");
        server_command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = server_command
            .spawn()
            .expect("long-lived synthetic server process");
        let server_pid = server.id().expect("server pid");
        let launch = test_managed_launch(game, server, None);
        assert!(!launch.keep_server_after_game_exit());
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("test-instance".to_owned(), launch);

        let mut exited = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let exited_now = match &mut *manager.lock_state() {
                SessionState::Active(_, launch) => launch.game_exited(),
                SessionState::Idle | SessionState::Starting(_) | SessionState::Stopping(_) => false,
            };
            if exited_now {
                exited = true;
                break;
            }
        }
        assert!(exited, "synthetic game child must exit");
        let ended = manager
            .reap_if_game_exited(Some(game_pid))
            .await
            .expect("normal auto-start launch must stop when the game exits");
        assert_eq!(ended.instance_id, "test-instance");
        assert!(!ended.server_only);
        assert_eq!(ended.game_pid, Some(game_pid));
        // The guard itself performs defensive reaping, so a command that runs
        // before the background watcher still cannot see an orphaned slot.
        assert!(!manager.is_occupied().await);
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
        for _ in 0..30 {
            if !process_listed(server_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !process_listed(server_pid),
            "SpaceNinjaServer synthetic child {server_pid} must stop after game exit"
        );
    }

    #[test]
    fn external_launch_preflight_skips_local_runtime_verification_but_still_verifies_files() {
        let root = tempfile::tempdir().expect("tempdir");
        let instance = root.path().join("Games/external-build");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"placeholder").unwrap();
        crate::installed_manifest::write_staged_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "external-preflight-test",
            "",
            None,
        )
        .unwrap();

        let local = launch_preflight(root.path(), &instance, true)
            .expect_err("local launch still requires the bundled runtime");
        assert_eq!(local.code, "runtime_invalid");
        let manifest = launch_preflight(root.path(), &instance, false)
            .expect("external launch must not require the local SpaceNinjaServer runtime");
        assert_eq!(manifest.catalog_id, "patch:44.1.4.1");

        std::fs::write(instance.join("Warframe.x64.exe"), b"modified").unwrap();
        let damaged = launch_preflight(root.path(), &instance, false)
            .expect_err("external launch still verifies the installed game manifest");
        assert_eq!(damaged.code, "installed_files_damaged");
    }

    #[tokio::test]
    async fn client_only_session_tracks_and_stops_the_game_without_a_server_child() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("long-lived synthetic game process");
        let game_pid = game.id();
        let launch = test_client_only_launch(game);
        assert!(!launch.server_managed());
        assert_eq!(launch.server_pid(), None);
        assert_eq!(launch.http_port(), None);
        assert_eq!(launch.https_port(), None);
        assert_eq!(launch.http_endpoint(), None);
        assert_eq!(launch.https_endpoint(), None);
        let view = super::SessionView::from_launch("external-build", &launch);
        assert_eq!(view.game_pid, Some(game_pid));
        assert!(!view.server_managed);
        assert!(!view.server_only);
        assert_eq!(view.server_pid, None);
        assert_eq!(view.http_port, None);
        assert_eq!(view.http_endpoint, None);
        assert_eq!(view.https_endpoint, None);

        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), launch);
        assert!(manager.has_active_session().await);
        assert_eq!(manager.active_server_managed().await, Some(false));
        assert!(manager.owned_ports().await.is_none());
        assert!(process_listed(game_pid));

        let stopped = stop_active_session(&manager)
            .await
            .expect("client-only session stops cleanly");
        assert!(!stopped.server_managed);
        for _ in 0..30 {
            if !process_listed(game_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !process_listed(game_pid),
            "external game process {game_pid} must be stopped with the session"
        );
        assert!(!manager.is_occupied().await);
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn server_only_session_serializes_flags_owns_ports_and_stops_cleanly() {
        let mut server_command = tokio::process::Command::new("cmd");
        server_command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = server_command
            .spawn()
            .expect("long-lived synthetic server process");
        let server_pid = server.id().expect("server pid");
        let launch = test_server_only_launch(server);
        assert!(launch.server_only());
        assert_eq!(launch.game_pid(), None);
        assert_eq!(launch.server_pid(), Some(server_pid));

        let view = super::SessionView::from_launch(super::SERVER_ONLY_SESSION_ID, &launch);
        assert_eq!(view.instance_id, "__server__");
        assert_eq!(view.game_pid, None);
        assert!(view.server_only);
        assert!(view.server_managed);
        assert_eq!(view.server_pid, Some(server_pid));
        assert_eq!(view.http_port, Some(18080));
        assert_eq!(
            view.http_endpoint.as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            view.https_endpoint.as_deref(),
            Some("https://127.0.0.1:18444")
        );
        assert_eq!(view.profile_directory, "");
        assert_eq!(view.player_data_backup, None);
        let serialized = serde_json::to_value(&view).expect("serialize SessionView");
        assert_eq!(serialized["instanceId"], "__server__");
        assert_eq!(serialized["gamePid"], serde_json::Value::Null);
        assert_eq!(serialized["serverOnly"], true);
        assert_eq!(serialized["serverManaged"], true);
        assert_eq!(serialized["serverPid"], server_pid);
        assert_eq!(serialized["httpPort"], 18080);

        let manager = SessionManager::new();
        *manager.lock_state() =
            SessionState::Active(super::SERVER_ONLY_SESSION_ID.to_owned(), launch);
        assert!(manager.has_active_session().await);
        assert!(manager.is_occupied().await);
        assert_eq!(manager.active_server_managed().await, Some(true));
        let owned = manager
            .owned_ports()
            .await
            .expect("server-only session owns its configured ports");
        assert_eq!((owned.http, owned.https), (18080, 18444));
        ensure_server_webui_available(manager.active_server_managed().await)
            .expect("server-only session keeps the Server WebUI available");
        assert_eq!(
            webui_url("server", owned.http).expect("server WebUI URL"),
            "http://127.0.0.1:18080/"
        );
        assert!(
            manager
                .reap_if_game_exited(Some(server_pid))
                .await
                .is_none(),
            "a game watcher PID must never reap a server-only session"
        );
        assert!(process_listed(server_pid));

        let stopped = stop_active_session(&manager)
            .await
            .expect("server-only session stops cleanly");
        assert!(stopped.server_only);
        assert_eq!(stopped.game_pid, None);
        assert!(stopped.server_managed);
        for _ in 0..30 {
            if !process_listed(server_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            !process_listed(server_pid),
            "standalone server process {server_pid} must be stopped"
        );
        assert!(!manager.is_occupied().await);
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn server_only_session_is_reaped_when_the_standalone_server_exits() {
        let mut server_command = tokio::process::Command::new("cmd");
        server_command
            .args(["/C", "exit", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = server_command
            .spawn()
            .expect("short-lived synthetic server process");
        let launch = test_server_only_launch(server);
        let manager = SessionManager::new();
        *manager.lock_state() =
            SessionState::Active(super::SERVER_ONLY_SESSION_ID.to_owned(), launch);

        let mut reaped = None;
        for _ in 0..100 {
            if let Some(view) = manager.reap_if_game_exited(None).await {
                reaped = Some(view);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let reaped = reaped.expect("exited standalone server must clear the session slot");
        assert!(reaped.server_only);
        assert_eq!(reaped.game_pid, None);
        assert!(!manager.is_occupied().await);
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn attached_game_exit_returns_session_to_server_only_without_stopping_server_or_viewer() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("short-lived synthetic game");
        let game_pid = game.id();
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let viewer = spawn_synthetic_long_lived_process().await;
        let viewer_pid = viewer.id().expect("viewer pid");
        let launch = test_attached_game_launch(game, server, Some(viewer), None);
        assert!(launch.keep_server_after_game_exit());
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("test-instance".to_owned(), launch);

        let mut transitioned = false;
        for _ in 0..100 {
            let ended = manager.reap_if_game_exited(Some(game_pid)).await;
            assert!(
                ended.is_none(),
                "an attached game exit must keep the server-only session instead of ending it"
            );
            if manager.is_server_only_active() {
                transitioned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            transitioned,
            "attached game exit must restore standalone mode"
        );
        wait_until_process_exits(game_pid).await;
        assert!(process_listed(server_pid));
        assert!(process_listed(viewer_pid));

        let view = {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, super::SERVER_ONLY_SESSION_ID);
                    assert!(launch.server_only());
                    assert!(launch.keep_server_after_game_exit());
                    assert_eq!(launch.server_pid(), Some(server_pid));
                    assert_eq!(launch.console_viewer_pid(), Some(viewer_pid));
                    super::SessionView::from_launch(id, launch)
                }
                _ => panic!("attached game exit must activate the standalone server slot"),
            }
        };
        assert_eq!(view.instance_id, "__server__");
        assert!(view.server_only);
        assert!(view.server_managed);
        assert_eq!(view.game_pid, None);
        assert_eq!(view.server_pid, Some(server_pid));
        assert_eq!(manager.active_server_managed().await, Some(true));
        assert!(manager.reap_if_game_exited(Some(game_pid)).await.is_none());
        assert!(process_listed(server_pid));
        assert!(process_listed(viewer_pid));

        let stopped = stop_active_session(&manager)
            .await
            .expect("stopping the restored standalone server");
        assert!(stopped.server_only);
        wait_until_process_exits(server_pid).await;
        wait_until_process_exits(viewer_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn stop_game_keep_server_stops_only_game_and_keeps_server_and_viewer_running() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("long-lived synthetic game");
        let game_pid = game.id();
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let viewer = spawn_synthetic_long_lived_process().await;
        let viewer_pid = viewer.id().expect("viewer pid");
        let launch = test_attached_game_launch(game, server, Some(viewer), None);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("test-instance".to_owned(), launch);

        let view = super::stop_game_keep_server_on_sessions(&manager)
            .await
            .expect("stop only the game while keeping the server");
        assert_eq!(view.instance_id, "__server__");
        assert!(view.server_only);
        assert!(view.server_managed);
        assert_eq!(view.game_pid, None);
        assert_eq!(view.server_pid, Some(server_pid));
        assert!(manager.is_server_only_active());
        assert!(process_listed(server_pid));
        assert!(process_listed(viewer_pid));
        wait_until_process_exits(game_pid).await;
        {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, super::SERVER_ONLY_SESSION_ID);
                    assert!(launch.server_only());
                    assert_eq!(launch.console_viewer_pid(), Some(viewer_pid));
                }
                _ => panic!("stop game keep server must leave an active standalone session"),
            }
        }

        let error = super::stop_game_keep_server_on_sessions(&manager)
            .await
            .expect_err("standalone mode has no running game to stop");
        assert_eq!(error.code, "game_not_running");
        assert!(process_listed(server_pid));
        assert!(process_listed(viewer_pid));

        let stopped = stop_active_session(&manager)
            .await
            .expect("stopping the restored standalone server");
        assert!(stopped.server_only);
        wait_until_process_exits(server_pid).await;
        wait_until_process_exits(viewer_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn attach_starting_guard_restores_a_running_standalone_server_on_failure() {
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let launch = test_server_only_launch(server);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Starting("test-instance".to_owned());
        {
            let _guard = super::AttachStartingGuard::new(&manager, "test-instance", launch);
        }
        {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, super::SERVER_ONLY_SESSION_ID);
                    assert!(launch.server_only());
                    assert_eq!(launch.server_pid(), Some(server_pid));
                }
                _ => panic!("failed attachment must restore the standalone server slot"),
            }
        }
        assert!(process_listed(server_pid));
        stop_active_session(&manager)
            .await
            .expect("stopping the restored standalone server");
        wait_until_process_exits(server_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn start_server_only_attaches_local_server_to_running_client_only_game() {
        let game = spawn_synthetic_long_lived_game();
        let game_pid = game.id();
        let launch = test_client_only_launch(game);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), launch);

        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let viewer = spawn_synthetic_long_lived_process().await;
        let viewer_pid = viewer.id().expect("viewer pid");
        let outcome = super::start_server_only_on_sessions(&manager, move || async move {
            Ok(test_server_only_launch_with_viewer(
                server,
                viewer,
                std::path::PathBuf::from("test-server.log"),
            ))
        })
        .await
        .expect("standalone server must start for a running client-only game");

        let view = match outcome {
            super::ServerStartOutcome::Attached(view) => view,
            super::ServerStartOutcome::Standalone(_) => {
                panic!("a server started during a client-only game must attach to that session")
            }
        };
        assert_eq!(view.instance_id, "external-build");
        assert_eq!(view.game_pid, Some(game_pid));
        assert!(view.server_managed);
        assert!(!view.server_only);
        assert_eq!(view.server_pid, Some(server_pid));
        assert_eq!(view.http_port, Some(18080));
        assert_eq!(
            view.http_endpoint.as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            view.https_endpoint.as_deref(),
            Some("https://127.0.0.1:18444")
        );
        assert!(
            process_listed(game_pid),
            "the client-only game must stay active"
        );
        assert!(
            process_listed(server_pid),
            "the local server must be running"
        );
        assert!(
            process_listed(viewer_pid),
            "the server console viewer must be running"
        );
        {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, "external-build");
                    assert_eq!(launch.game_pid(), Some(game_pid));
                    assert_eq!(launch.server_pid(), Some(server_pid));
                    assert_eq!(launch.console_viewer_pid(), Some(viewer_pid));
                    assert!(launch.server_managed());
                    assert!(!launch.server_only());
                    assert!(launch.keep_server_after_game_exit());
                }
                _ => panic!("attached session must stay active under the game instance id"),
            }
        }
        assert!(manager.owned_ports().await.is_some());
        assert_eq!(manager.active_server_managed().await, Some(true));

        let stopped = stop_active_session(&manager)
            .await
            .expect("stopping the game and its attached server");
        assert_eq!(stopped.game_pid, Some(game_pid));
        assert_eq!(stopped.server_pid, Some(server_pid));
        wait_until_process_exits(game_pid).await;
        wait_until_process_exits(server_pid).await;
        wait_until_process_exits(viewer_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn stop_game_keep_server_after_attach_stops_only_the_game() {
        let game = spawn_synthetic_long_lived_game();
        let game_pid = game.id();
        let launch = test_client_only_launch(game);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), launch);

        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let viewer = spawn_synthetic_long_lived_process().await;
        let viewer_pid = viewer.id().expect("viewer pid");
        super::start_server_only_on_sessions(&manager, move || async move {
            Ok(test_server_only_launch_with_viewer(
                server,
                viewer,
                std::path::PathBuf::from("test-server.log"),
            ))
        })
        .await
        .expect("attach server before stopping the game");

        let kept = super::stop_game_keep_server_on_sessions(&manager)
            .await
            .expect("stop the game while keeping the attached server");
        assert_eq!(kept.instance_id, super::SERVER_ONLY_SESSION_ID);
        assert_eq!(kept.game_pid, None);
        assert_eq!(kept.server_pid, Some(server_pid));
        assert!(kept.server_managed);
        assert!(kept.server_only);
        assert_eq!(manager.active_server_managed().await, Some(true));
        wait_until_process_exits(game_pid).await;
        assert!(
            process_listed(server_pid),
            "stopping the game must not terminate the attached server"
        );
        assert!(
            process_listed(viewer_pid),
            "stopping the game must not terminate the server console viewer"
        );
        {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, super::SERVER_ONLY_SESSION_ID);
                    assert!(launch.server_only());
                    assert_eq!(launch.game_pid(), None);
                    assert_eq!(launch.server_pid(), Some(server_pid));
                    assert_eq!(launch.console_viewer_pid(), Some(viewer_pid));
                }
                _ => panic!("keep-server stop must leave a standalone server-only session"),
            }
        }
        assert!(manager.is_server_only_active());

        let stopped = stop_active_session(&manager)
            .await
            .expect("stopping the restored standalone server");
        assert!(stopped.server_only);
        wait_until_process_exits(server_pid).await;
        wait_until_process_exits(viewer_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn failed_start_server_only_leaves_running_client_only_game_intact() {
        let game = spawn_synthetic_long_lived_game();
        let game_pid = game.id();
        let launch = test_client_only_launch(game);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), launch);

        let failure = super::SessionCommandError::new(
            "server_port_in_use",
            "A server port is already in use.",
            true,
        );
        let error = super::start_server_only_on_sessions(&manager, move || async move {
            Err::<crate::launch_service::ManagedLaunch, super::SessionCommandError>(failure)
        })
        .await
        .expect_err("a failed standalone server start must surface its error");
        assert_eq!(error.code, "server_port_in_use");
        {
            let mut state = manager.lock_state();
            match &mut *state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, "external-build");
                    assert_eq!(launch.game_pid(), Some(game_pid));
                    assert!(!launch.server_managed());
                    assert_eq!(launch.server_pid(), None);
                    assert!(!launch.server_only());
                    assert!(launch.is_running());
                }
                _ => panic!("failed server start must restore the running client-only session"),
            }
        }
        assert!(
            process_listed(game_pid),
            "a failed server start must leave the running game untouched"
        );
        let stopped = stop_active_session(&manager)
            .await
            .expect("stop the untouched client-only game");
        assert_eq!(stopped.game_pid, Some(game_pid));
        assert!(!stopped.server_managed);
        wait_until_process_exits(game_pid).await;
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn watchers_survive_starting_state_and_resume_after_activation() {
        let game = spawn_synthetic_long_lived_game();
        let game_pid = game.id();
        let game_launch = test_client_only_launch(game);
        let manager = SessionManager::new();
        let mut expected_server_pid = None;
        *manager.lock_state() = SessionState::Starting("external-build".to_owned());
        assert!(matches!(
            super::poll_game_session_watcher(&manager, game_pid, &mut expected_server_pid).await,
            super::WatcherTick::Continue
        ));
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), game_launch);
        assert!(matches!(
            super::poll_game_session_watcher(&manager, game_pid, &mut expected_server_pid).await,
            super::WatcherTick::Continue
        ));
        assert!(
            process_listed(game_pid),
            "the game watcher must remain attached after a Starting transition"
        );
        stop_active_session(&manager)
            .await
            .expect("stop the synthetic game");
        wait_until_process_exits(game_pid).await;

        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let server_launch = test_server_only_launch(server);
        *manager.lock_state() = SessionState::Starting(super::SERVER_ONLY_SESSION_ID.to_owned());
        assert!(matches!(
            super::poll_server_only_session_watcher(&manager, server_pid).await,
            super::WatcherTick::Continue
        ));
        *manager.lock_state() =
            SessionState::Active(super::SERVER_ONLY_SESSION_ID.to_owned(), server_launch);
        assert!(matches!(
            super::poll_server_only_session_watcher(&manager, server_pid).await,
            super::WatcherTick::Continue
        ));
        assert!(
            process_listed(server_pid),
            "the standalone server watcher must keep polling after Starting"
        );
        stop_active_session(&manager)
            .await
            .expect("stop the synthetic standalone server");
        wait_until_process_exits(server_pid).await;
    }

    #[tokio::test]
    async fn server_only_watcher_reaps_only_its_expected_server_pid() {
        let mut command = tokio::process::Command::new("cmd");
        command
            .args(["/C", "ping", "-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = command.spawn().expect("short-lived synthetic server");
        let server_pid = server.id().expect("server pid");
        let launch = test_server_only_launch(server);
        let manager = SessionManager::new();
        *manager.lock_state() =
            SessionState::Active(super::SERVER_ONLY_SESSION_ID.to_owned(), launch);
        let mut exited = false;
        for _ in 0..200 {
            let running = {
                let mut state = manager.lock_state();
                match &mut *state {
                    SessionState::Active(_, launch) => launch.server_running(),
                    _ => true,
                }
            };
            if !running {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(exited, "synthetic server must exit before watcher polling");

        let stale_pid = server_pid.wrapping_add(1);
        assert!(matches!(
            super::poll_server_only_session_watcher(&manager, stale_pid).await,
            super::WatcherTick::Exit
        ));
        assert!(manager.is_server_only_active());
        assert!(
            manager
                .reap_server_only_if_exited(stale_pid)
                .await
                .is_none(),
            "a stale watcher PID must not clear the active standalone session"
        );
        assert!(manager.is_server_only_active());

        let ended = manager
            .reap_server_only_if_exited(server_pid)
            .await
            .expect("the matching standalone server watcher reaps the exited server");
        assert!(ended.server_only);
        assert_eq!(ended.server_pid, Some(server_pid));
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));
    }

    #[tokio::test]
    async fn start_server_only_replaces_exited_client_only_game_with_standalone_server() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("short-lived client-only game");
        let game_launch = test_client_only_launch(game);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("external-build".to_owned(), game_launch);
        let mut exited = false;
        for _ in 0..200 {
            let game_exited = {
                let mut state = manager.lock_state();
                match &mut *state {
                    SessionState::Active(_, launch) => launch.game_exited(),
                    _ => false,
                }
            };
            if game_exited {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            exited,
            "synthetic game must exit before server start completes"
        );

        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let outcome = super::start_server_only_on_sessions(&manager, move || async move {
            Ok(test_server_only_launch(server))
        })
        .await
        .expect("standalone server must replace an already exited client-only game");
        let view = match outcome {
            super::ServerStartOutcome::Standalone(view) => view,
            super::ServerStartOutcome::Attached(_) => {
                panic!("an exited game must not receive an attached server")
            }
        };
        assert_eq!(view.instance_id, super::SERVER_ONLY_SESSION_ID);
        assert!(view.server_only);
        assert!(view.server_managed);
        assert_eq!(view.game_pid, None);
        assert_eq!(view.server_pid, Some(server_pid));
        assert!(manager.is_server_only_active());
        {
            let state = manager.lock_state();
            match &*state {
                SessionState::Active(id, launch) => {
                    assert_eq!(id, super::SERVER_ONLY_SESSION_ID);
                    assert!(launch.server_only());
                    assert_eq!(launch.game_pid(), None);
                    assert_eq!(launch.server_pid(), Some(server_pid));
                }
                _ => panic!("the started server must activate as a standalone session"),
            }
        }
        assert!(process_listed(server_pid));
        stop_active_session(&manager)
            .await
            .expect("stop the promoted standalone server");
        wait_until_process_exits(server_pid).await;
    }

    #[test]
    fn server_webui_rejects_client_only_sessions_but_normal_local_sessions_remain_allowed() {
        let error = ensure_server_webui_available(Some(false))
            .expect_err("client-only session must not open the local Server WebUI");
        assert_eq!(error.code, "server_webui_unavailable");
        assert!(error.message.contains("external server"));
        ensure_server_webui_available(Some(true)).expect("managed local server remains allowed");
        ensure_server_webui_available(None).expect("no active session keeps configured fallback");
    }

    #[tokio::test]
    async fn cache_cleanup_gate_refuses_an_active_launcher_session() {
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("synthetic running game process");
        let mut server_command = tokio::process::Command::new("cmd");
        server_command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = server_command
            .spawn()
            .expect("synthetic running server process");
        let launch = test_managed_launch(game, server, None);
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Active("cache-test".to_owned(), launch);

        assert!(manager.has_active_session().await);
        let error =
            crate::cache_storage::ensure_cache_clear_allowed(false, manager.is_occupied().await)
                .expect_err("an active session must block cleanup");
        assert_eq!(error.code, "cache_clear_busy");
        assert!(error.message.contains("session"));

        let launch = match std::mem::replace(&mut *manager.lock_state(), SessionState::Idle) {
            SessionState::Active(_, launch) => launch,
            _ => panic!("active test launch"),
        };
        launch.stop().await;
        assert!(!manager.is_occupied().await);
    }

    #[tokio::test]
    async fn starting_reservation_is_nonblocking_and_drop_guard_resets_only_its_own_slot() {
        let manager = SessionManager::new();
        *manager.lock_state() = SessionState::Starting("slow-launch".to_owned());

        assert!(manager.has_active_session().await);
        assert!(manager.owned_ports().await.is_none());
        assert!(matches!(
            &*manager.lock_state(),
            SessionState::Starting(id) if id == "slow-launch"
        ));
        let occupied = tokio::time::timeout(Duration::from_millis(100), manager.is_occupied())
            .await
            .expect("Starting occupancy must not wait on any prelaunch work");
        assert!(occupied);

        {
            let _guard = super::StartingGuard::new(&manager, "slow-launch");
        }
        assert!(
            matches!(&*manager.lock_state(), SessionState::Idle),
            "dropping an unfinished launch guard clears its Starting reservation"
        );

        *manager.lock_state() = SessionState::Starting("slow-launch".to_owned());
        {
            let _other = super::StartingGuard::new(&manager, "different-launch");
        }
        assert!(
            matches!(&*manager.lock_state(), SessionState::Starting(id) if id == "slow-launch"),
            "an unrelated guard must not clear this launch slot"
        );
        *manager.lock_state() = SessionState::Idle;
    }

    #[test]
    fn installed_scan_surfaces_optional_english_patch_availability_and_applied_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let instance = root.join("Games/user-5.1.0");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(
            instance.join("Warframe.exe"),
            b"synthetic Beta 2 executable",
        )
        .unwrap();
        std::fs::write(instance.join("H.Misc_ru.cache"), b"original Russian cache").unwrap();
        std::fs::write(instance.join("H.Misc_ru.toc"), b"original Russian toc").unwrap();
        let languages = vec!["ru".to_owned()];
        let graphics = vec!["dx11".to_owned()];
        let metadata = crate::installed_manifest::ManifestWriteMetadata {
            executable_name: "Warframe.exe",
            supported_languages: &languages,
            supported_graphics_drivers: &graphics,
            install_kind: crate::installed_manifest::INSTALL_KIND_USER_IMPORT,
            sideload_required: None,
        };
        crate::installed_manifest::write_staged_manifest_with_metadata(
            &instance,
            "user:5.1.0",
            "5.1.0",
            None,
            "optional-patch-scan-fixture",
            "",
            &[],
            &metadata,
            None,
        )
        .unwrap();

        let before = super::scan_installed(root).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(
            before[0].optional_patch_label.as_deref(),
            Some("5.1.0 English patch")
        );
        assert!(!before[0].optional_patch_applied);
        assert_eq!(before[0].integrity_status, "ok");

        let patch = crate::user_install_import::optional_english_patch_for("user:5.1.0", "5.1.0")
            .unwrap()
            .unwrap();
        let updated = b"synthetic English cache after applying the pinned patch";
        std::fs::write(instance.join("H.Misc_ru.cache"), updated).unwrap();
        crate::installed_manifest::record_optional_patch_applied(
            &instance,
            &patch.id,
            &patch.sha256,
            &[(
                "H.Misc_ru.cache".to_owned(),
                updated.len() as u64,
                format!("{:x}", Sha256::digest(updated)),
            )],
        )
        .unwrap();

        let after = super::scan_installed(root).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].optional_patch_label.as_deref(),
            Some("5.1.0 English patch")
        );
        assert!(after[0].optional_patch_applied);
        assert_eq!(after[0].integrity_status, "ok");
    }

    #[tokio::test]
    async fn stopping_state_keeps_the_session_occupied_until_the_guard_drops() {
        let manager = SessionManager::new();
        manager.mark_stopping_for_test("slow-stop");
        assert!(manager.has_active_session().await);
        assert!(manager.owned_ports().await.is_none());
        assert!(manager.reap_exited_game().await.is_none());
        assert!(manager.is_occupied().await);

        {
            let _guard = super::StoppingGuard::new(&manager, "slow-stop");
        }
        assert!(matches!(&*manager.lock_state(), SessionState::Idle));

        manager.mark_stopping_for_test("slow-stop");
        {
            let mut guard = super::StoppingGuard::new(&manager, "slow-stop");
            guard.disarm();
        }
        assert!(matches!(&*manager.lock_state(), SessionState::Stopping(id) if id == "slow-stop"));

        {
            let _other = super::StoppingGuard::new(&manager, "different-session");
        }
        assert!(
            matches!(&*manager.lock_state(), SessionState::Stopping(id) if id == "slow-stop"),
            "an unrelated stop guard must not clear this session slot"
        );
    }

    #[tokio::test]
    async fn session_maintenance_gate_refuses_jobs_sessions_and_a_held_lock() {
        let _gate = MAINTENANCE_TEST_GATE.lock().await;
        let jobs = crate::jobs::JobManager::new();
        let sessions = SessionManager::new();
        let job = jobs.create("prepare", "45.0.0");
        let error = super::acquire_session_idle_maintenance(
            &jobs,
            &sessions,
            "remove_jobs_active",
            "job",
            "remove_session_active",
            "session",
            "remove_busy",
            "busy",
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "remove_jobs_active");
        job.succeed(serde_json::json!({}), "done");

        let sessions = SessionManager::new();
        sessions.mark_starting_for_test("occupied");
        let error = super::acquire_session_idle_maintenance(
            &jobs,
            &sessions,
            "remove_jobs_active",
            "job",
            "remove_session_active",
            "session",
            "remove_busy",
            "busy",
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "remove_session_active");

        let idle = SessionManager::new();
        let first = super::acquire_session_idle_maintenance(
            &jobs,
            &idle,
            "remove_jobs_active",
            "job",
            "remove_session_active",
            "session",
            "remove_busy",
            "busy",
        )
        .await
        .expect("idle gate opens");
        let busy = super::acquire_session_idle_maintenance(
            &jobs,
            &idle,
            "remove_jobs_active",
            "job",
            "remove_session_active",
            "session",
            "remove_busy",
            "busy",
        )
        .await
        .unwrap_err();
        assert_eq!(busy.code, "remove_busy");
        drop(first);
    }

    #[tokio::test]
    async fn start_install_refuses_a_root_that_still_needs_first_run_setup() {
        let temp = tempfile::tempdir().unwrap();
        let paths = std::sync::Arc::new(super::AppPaths::new(temp.path().to_path_buf(), true));
        let jobs = std::sync::Arc::new(crate::jobs::JobManager::new());
        let error = super::start_install_with(&paths, &jobs, "patch:37.0.6".to_owned())
            .await
            .unwrap_err();
        assert_eq!(error.code, "runtime_not_ready");
        assert!(!jobs.has_active());
        assert!(!temp.path().join("Launcher/cache").exists());
    }

    #[test]
    fn prepare_install_request_uses_dynamic_cached_bootstrapper_for_all_size_changes() {
        let policy = crate::toolchain::load_toolchain_policy().unwrap();
        let pinned_size = policy.bootstrapper.size_bytes as usize;
        for (label, size) in [
            ("larger", pinned_size + 311),
            ("same", pinned_size),
            ("smaller", pinned_size.saturating_sub(311).max(1)),
        ] {
            let root = tempfile::tempdir().unwrap();
            let app_root = root.path();
            let cache = app_root.join("Launcher/cache");
            let base = cache.join("bases").join("230411-123456789");
            std::fs::create_dir_all(base.join("Content")).unwrap();
            std::fs::write(base.join("Warframe.x64.exe"), b"synthetic patch executable").unwrap();
            std::fs::write(base.join("Content").join("asset.bin"), b"synthetic asset").unwrap();
            let executable_sha =
                crate::install_service::sha256_file(&base.join("Warframe.x64.exe")).unwrap();
            let bytes: Vec<u8> = (0..size)
                .map(|index| ((index * 37 + size) % 251) as u8)
                .collect();
            let dynamic_sha = write_active_bootstrapper(app_root, "0.14.3", &bytes);
            let mut plan = synthetic_patch_plan(
                "patch:37.0.6",
                "37.0.6",
                crate::install_service::PayloadExtractor::SteamBase,
            );
            plan.bootstrapper_sha256 = Some(policy.bootstrapper.sha256.to_ascii_lowercase());
            plan.patched_executable_sha256 = executable_sha.clone();
            plan.sideloadified_executable_sha256 = executable_sha;
            crate::install_service::write_install_plan(&cache, &plan).unwrap();

            let request = prepare_install_request(app_root, "patch:37.0.6")
                .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(
                request.bootstrapper_sha256.as_deref(),
                Some(dynamic_sha.as_str()),
                "{label}"
            );
            crate::install_service::install_cached_build(&request)
                .unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(
                std::fs::read(request.final_directory.join("dwmapi.dll")).unwrap(),
                bytes,
                "{label}: installed DLL must be the active dynamic cache"
            );
            assert_eq!(
                std::fs::read(crate::layout::LauncherLayout::new(app_root).bootstrapper_dll())
                    .unwrap(),
                bytes,
                "{label}: cache DLL must stay byte-identical"
            );
        }
    }

    fn write_cache_preferences(root: &std::path::Path, keep_download_cache: bool) {
        let state = root.join("Launcher/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("preferences.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schemaVersion": 1,
                "keepDownloadCache": keep_download_cache,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn write_finalization_plan(
        root: &std::path::Path,
        catalog_id: &str,
        target_version: &str,
        base_directory: &str,
        patch_archive: Option<&str>,
    ) {
        let digest = "a".repeat(64);
        let mut value = serde_json::json!({
            "schemaVersion": 1,
            "catalogId": catalog_id,
            "targetVersion": target_version,
            "bootstrapperDll": "dwmapi.dll",
            "bootstrapperSource": "tools\\bootstrapper\\dwmapi.dll",
            "baseDirectory": base_directory,
            "bootstrapperSha256": digest,
            "patchedExecutableSha256": "b".repeat(64),
            "sideloadifiedExecutableSha256": "c".repeat(64),
        });
        if let Some(patch_archive) = patch_archive {
            value["patchArchive"] = serde_json::json!(patch_archive);
            value["archiveSha256"] = serde_json::json!("d".repeat(64));
            value["sevenZipExecutable"] = serde_json::json!("tools\\7z\\7z.exe");
        }
        let plans = root.join("Launcher/cache").join("plans");
        std::fs::create_dir_all(&plans).unwrap();
        let name = crate::catalog_identity::catalog_storage_id(catalog_id).unwrap();
        std::fs::write(
            plans.join(format!("{name}.json")),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn synthetic_install_receipt(
        root: &std::path::Path,
        catalog_id: &str,
        target_version: &str,
    ) -> InstallReceipt {
        InstallReceipt {
            operation_id: "install-cache-cleanup-test".to_owned(),
            catalog_id: catalog_id.to_owned(),
            target_version: target_version.to_owned(),
            instance_directory: root.join("Games").join("cache-cleanup-test"),
            executable_sha256: "a".repeat(64),
            bootstrapper_sha256: None,
            archive_sha256: "b".repeat(64),
            installed_files: 1,
            installed_bytes: 1,
            manifest_sha256: "c".repeat(64),
        }
    }

    async fn wait_for_terminal_job(jobs: &Arc<JobManager>, id: &str) -> crate::jobs::JobView {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let view = jobs.get(id).expect("job remains tracked").view();
            if view.status != "running" {
                return view;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job {id} did not finish in time: {view:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn successful_install_with_default_preferences_frees_its_download_cache() {
        let _gate = MAINTENANCE_TEST_GATE.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-000000000000000007");
        std::fs::create_dir_all(base.join("Content")).unwrap();
        let executable = base.join("Warframe.x64.exe");
        std::fs::write(
            &executable,
            b"synthetic U8 executable for automatic cleanup",
        )
        .unwrap();
        std::fs::write(
            base.join("Content").join("payload.bin"),
            b"downloaded base payload",
        )
        .unwrap();
        let executable_sha = crate::install_service::sha256_file(&executable).unwrap();
        let unrelated = cache
            .join("bases")
            .join("230411-unrelated")
            .join("base.bin");
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(&unrelated, b"another build's base").unwrap();
        let layout = crate::layout::LauncherLayout::new(root);
        let tool = layout.tools_dir().join("7z").join("7z.exe");
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::write(&tool, b"pinned tool").unwrap();
        let bootstrapper = layout.bootstrapper_dll();
        std::fs::create_dir_all(bootstrapper.parent().unwrap()).unwrap();
        std::fs::write(&bootstrapper, b"pinned bootstrapper").unwrap();
        let mango_metadata = cache
            .join("mango-work")
            .join("230411_000000000000000007.json");
        std::fs::create_dir_all(mango_metadata.parent().unwrap()).unwrap();
        std::fs::write(&mango_metadata, b"small Steam manifest metadata").unwrap();
        let catalog_id = "steam:9176710083987114410";
        let plan = crate::install_service::InstallPlan {
            schema_version: crate::install_service::INSTALL_PLAN_SCHEMA_VERSION,
            catalog_id: catalog_id.to_owned(),
            target_version: "7.3.0".to_owned(),
            bootstrapper_dll: None,
            bootstrapper_source: None,
            bootstrapper_sha256: None,
            base_directory: r"bases\230411-000000000000000007".to_owned(),
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: crate::install_service::PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
        };
        let plan_path = crate::install_service::write_install_plan(&cache, &plan).unwrap();
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());

        let started = super::start_install_with(&paths, &jobs, catalog_id.to_owned())
            .await
            .expect("start synthetic no-Bootstrapper install");
        let finished = wait_for_terminal_job(&jobs, &started.id).await;
        assert_eq!(finished.status, "succeeded", "{:?}", finished.error);
        assert_eq!(finished.phase, "completed");
        assert_eq!(finished.result.as_ref().unwrap()["catalogId"], catalog_id);
        let installed = layout.game_dir("7.3.0");
        assert!(installed.join("Warframe.x64.exe").is_file());
        assert!(
            !base.exists(),
            "completed build's base directory must be freed"
        );
        assert!(!plan_path.exists(), "completed plan must be removed");
        assert!(unrelated.is_file(), "unrelated base directory must remain");
        assert!(tool.is_file(), "Launcher/tools must remain intact");
        assert!(
            bootstrapper.is_file(),
            "OpenWF-Core/Bootstrapper must remain intact"
        );
        assert!(
            !mango_metadata.exists(),
            "completed build's Mango manifest metadata must be freed"
        );
        assert!(
            cache.join("mango-work").is_dir(),
            "an unrelated incomplete base folder must keep resumable Mango work"
        );
        let (bases_after, _) =
            crate::cache_storage::cache_storage_usage(root).expect("cache usage after cleanup");
        assert_eq!(bases_after.bytes, b"another build's base".len() as u64);
        assert_eq!(bases_after.items, 1);
        assert!(!jobs.has_active());
    }

    #[tokio::test]
    async fn successful_install_finalization_keeps_base_and_patch_when_preference_is_on() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-111");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("base.bin"), b"downloaded base").unwrap();
        let patch = cache.join("patches").join("completed.7z");
        std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
        std::fs::write(&patch, b"downloaded patch").unwrap();
        let mango_metadata = cache.join("mango-work").join("230411-111.json");
        std::fs::create_dir_all(mango_metadata.parent().unwrap()).unwrap();
        std::fs::write(&mango_metadata, b"mango manifest metadata kept with cache").unwrap();
        let plan_path = cache.join("plans").join("patch-44.1.4.1.json");
        write_finalization_plan(
            root,
            "patch:44.1.4.1",
            "44.1.4.1",
            r"bases\230411-111",
            Some(r"patches\completed.7z"),
        );
        write_cache_preferences(root, true);
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());
        let handle = jobs.create("install", "44.1.4.1");
        let receipt = synthetic_install_receipt(root, "patch:44.1.4.1", "44.1.4.1");
        let log = crate::launcher_log::LauncherLog::new(Arc::clone(&paths));

        super::finish_successful_install_with_log(&paths, &handle, receipt, Some(&log)).await;

        let finished = handle.view();
        assert_eq!(finished.status, "succeeded", "{:?}", finished.error);
        assert_eq!(finished.phase, "completed");
        assert_eq!(
            finished.result.as_ref().unwrap()["catalogId"],
            "patch:44.1.4.1"
        );
        assert!(
            base.is_dir(),
            "cached base must be kept when preference is on"
        );
        assert!(
            patch.is_file(),
            "cached patch must be kept when preference is on"
        );
        assert!(
            mango_metadata.is_file(),
            "Mango metadata must be kept when preference is on"
        );
        assert!(plan_path.is_file(), "reusable plan must be kept");
        assert!(!crate::launcher_log::launcher_log_path(root).exists());
    }

    #[tokio::test]
    async fn failed_install_keeps_cached_base_and_patch_for_retry() {
        let _gate = MAINTENANCE_TEST_GATE.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-000000000000000007");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("Warframe.x64.exe"), b"synthetic failed install").unwrap();
        let patch = cache.join("patches").join("synthetic.7z");
        std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
        std::fs::write(&patch, b"downloaded patch retained for retry").unwrap();
        let mango_metadata = cache
            .join("mango-work")
            .join("230411-000000000000000007.json");
        std::fs::create_dir_all(mango_metadata.parent().unwrap()).unwrap();
        std::fs::write(&mango_metadata, b"failed install keeps Mango metadata").unwrap();
        // The registry's verified no-DLL 7.3.0 row keeps this fixture focused on
        // archive verification failure rather than Bootstrapper setup.
        let catalog_id = "steam:9176710083987114410";
        let plan = crate::install_service::InstallPlan {
            schema_version: crate::install_service::INSTALL_PLAN_SCHEMA_VERSION,
            catalog_id: catalog_id.to_owned(),
            target_version: "7.3.0".to_owned(),
            bootstrapper_dll: None,
            bootstrapper_source: None,
            bootstrapper_sha256: None,
            base_directory: r"bases\230411-000000000000000007".to_owned(),
            patch_archive: Some(r"patches\synthetic.7z".to_owned()),
            // Deliberately wrong: verification must fail before any commit.
            archive_sha256: Some("0".repeat(64)),
            seven_zip_executable: Some(r"tools\7z\7z.exe".to_owned()),
            sideloadify_executable: None,
            sideloadify_sha256: None,
            patched_executable_sha256: "a".repeat(64),
            sideloadified_executable_sha256: "a".repeat(64),
            payload_extractor: crate::install_service::PayloadExtractor::Directory7z,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
        };
        let plan_path = crate::install_service::write_install_plan(&cache, &plan).unwrap();
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());
        let started = super::start_install_with(&paths, &jobs, catalog_id.to_owned())
            .await
            .expect("start deliberately failing synthetic patch install");
        let finished = wait_for_terminal_job(&jobs, &started.id).await;
        assert_eq!(finished.status, "failed");
        assert_eq!(finished.phase, "failed");
        assert_eq!(finished.error.as_ref().unwrap().code, "install_failed");
        assert!(base.is_dir(), "failed install must keep its cached base");
        assert!(
            patch.is_file(),
            "failed install must keep its cached patch archive"
        );
        assert!(
            mango_metadata.is_file(),
            "failed install must keep Mango manifest metadata for retry"
        );
        assert!(
            plan_path.is_file(),
            "failed install must keep its plan for retry"
        );
        assert!(
            !root
                .join("Games")
                .join("steam-9176710083987114410")
                .exists()
        );
        assert!(!jobs.has_active());
    }

    #[tokio::test]
    async fn cancelled_install_keeps_cached_base_for_resume() {
        let _gate = MAINTENANCE_TEST_GATE.lock().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-000000000000000007");
        std::fs::create_dir_all(&base).unwrap();
        let executable = base.join("Warframe.x64.exe");
        let file = std::fs::File::create(&executable).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        drop(file);
        let executable_sha = crate::install_service::sha256_file(&executable).unwrap();
        let unrelated_patch = cache.join("patches").join("retained.7z");
        std::fs::create_dir_all(unrelated_patch.parent().unwrap()).unwrap();
        std::fs::write(&unrelated_patch, b"retained patch cache").unwrap();
        let mango_metadata = cache
            .join("mango-work")
            .join("230411-000000000000000007.json");
        std::fs::create_dir_all(mango_metadata.parent().unwrap()).unwrap();
        std::fs::write(&mango_metadata, b"cancelled install keeps Mango metadata").unwrap();
        let catalog_id = "steam:9176710083987114410";
        let plan = crate::install_service::InstallPlan {
            schema_version: crate::install_service::INSTALL_PLAN_SCHEMA_VERSION,
            catalog_id: catalog_id.to_owned(),
            target_version: "7.3.0".to_owned(),
            bootstrapper_dll: None,
            bootstrapper_source: None,
            bootstrapper_sha256: None,
            base_directory: r"bases\230411-000000000000000007".to_owned(),
            patch_archive: None,
            archive_sha256: None,
            seven_zip_executable: None,
            sideloadify_executable: None,
            sideloadify_sha256: None,
            patched_executable_sha256: executable_sha.clone(),
            sideloadified_executable_sha256: executable_sha,
            payload_extractor: crate::install_service::PayloadExtractor::SteamBase,
            wimlib_executable: None,
            wimlib_sha256: None,
            cached_wim_container: None,
            cached_wim_sha256: None,
            legacy_fixes: Vec::new(),
        };
        let plan_path = crate::install_service::write_install_plan(&cache, &plan).unwrap();
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());
        let started = super::start_install_with(&paths, &jobs, catalog_id.to_owned())
            .await
            .expect("start cancellable synthetic install");
        jobs.get(&started.id)
            .expect("running job handle")
            .request_cancel();
        let finished = wait_for_terminal_job(&jobs, &started.id).await;
        assert_eq!(finished.status, "cancelled", "{:?}", finished.error);
        assert_eq!(finished.phase, "cancelled");
        assert!(
            base.join("Warframe.x64.exe").is_file(),
            "cancelled install must keep its cached base"
        );
        assert!(
            plan_path.is_file(),
            "cancelled install must keep its plan for resume"
        );
        assert!(
            unrelated_patch.is_file(),
            "cancelled install must not touch cached patches"
        );
        assert!(
            mango_metadata.is_file(),
            "cancelled install must keep Mango manifest metadata for resume"
        );
        assert!(
            !root
                .join("Games")
                .join("steam-9176710083987114410")
                .exists()
        );
        assert!(!jobs.has_active());
    }

    #[tokio::test]
    async fn cache_cleanup_error_is_logged_but_the_committed_install_still_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let tool = cache.join("tools").join("7z").join("7z.exe");
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::write(&tool, b"pinned tool outside Launcher/cache/bases").unwrap();
        // The plan is parseable but points outside the only automatic-cleanup scope.
        write_finalization_plan(root, "patch:44.1.4.1", "44.1.4.1", r"tools\7z", None);
        let plan_path = cache.join("plans").join("patch-44.1.4.1.json");
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());
        let handle = jobs.create("install", "44.1.4.1");
        let receipt = synthetic_install_receipt(root, "patch:44.1.4.1", "44.1.4.1");
        let log = crate::launcher_log::LauncherLog::new(Arc::clone(&paths));

        super::finish_successful_install_with_log(&paths, &handle, receipt, Some(&log)).await;

        let finished = handle.view();
        assert_eq!(finished.status, "succeeded", "{:?}", finished.error);
        assert_eq!(finished.phase, "completed");
        assert_eq!(
            finished.result.as_ref().unwrap()["catalogId"],
            "patch:44.1.4.1"
        );
        assert!(tool.is_file(), "out-of-scope tools must never be touched");
        assert!(
            plan_path.is_file(),
            "refused cleanup leaves the plan in place"
        );
        let contents =
            std::fs::read_to_string(crate::launcher_log::launcher_log_path(root)).unwrap();
        assert!(contents.contains("level=WARN event=install.cache_cleanup_failed"));
        assert!(contents.contains("stage=\"cleanup\""));
        assert!(contents.contains("error.code=\"cache_cleanup_outside_scope\""));
        assert!(contents.contains("catalog_id=\"patch:44.1.4.1\""));
    }

    #[tokio::test]
    async fn unreadable_preferences_skip_cleanup_safely_and_log_a_warning() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("Launcher/cache");
        let base = cache.join("bases").join("230411-111");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("base.bin"), b"kept base").unwrap();
        let patch = cache.join("patches").join("completed.7z");
        std::fs::create_dir_all(patch.parent().unwrap()).unwrap();
        std::fs::write(&patch, b"kept patch").unwrap();
        let mango_metadata = cache.join("mango-work").join("230411-111.json");
        std::fs::create_dir_all(mango_metadata.parent().unwrap()).unwrap();
        std::fs::write(
            &mango_metadata,
            b"unreadable preferences keep Mango metadata",
        )
        .unwrap();
        write_finalization_plan(
            root,
            "patch:44.1.4.1",
            "44.1.4.1",
            r"bases\230411-111",
            Some(r"patches\completed.7z"),
        );
        let plan_path = cache.join("plans").join("patch-44.1.4.1.json");
        let state = root.join("Launcher/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("preferences.json"),
            b"{ definitely not valid json",
        )
        .unwrap();
        let paths = Arc::new(AppPaths::new(root.to_path_buf(), false));
        let jobs = Arc::new(JobManager::new());
        let handle = jobs.create("install", "44.1.4.1");
        let receipt = synthetic_install_receipt(root, "patch:44.1.4.1", "44.1.4.1");
        let log = crate::launcher_log::LauncherLog::new(Arc::clone(&paths));

        super::finish_successful_install_with_log(&paths, &handle, receipt, Some(&log)).await;

        assert_eq!(handle.view().status, "succeeded");
        assert!(
            base.join("base.bin").is_file(),
            "unreadable preferences must keep the base"
        );
        assert!(
            patch.is_file(),
            "unreadable preferences must keep the patch archive"
        );
        assert!(
            mango_metadata.is_file(),
            "unreadable preferences must keep Mango metadata"
        );
        assert!(plan_path.is_file());
        let contents =
            std::fs::read_to_string(crate::launcher_log::launcher_log_path(root)).unwrap();
        assert!(contents.contains("level=WARN event=install.cache_cleanup_skipped"));
        assert!(contents.contains("stage=\"preferences\""));
        assert!(contents.contains("error.code=\"preferences_invalid\""));
    }

    fn write_open_folder_fixture(root: &std::path::Path, folder: &str) {
        let instance = crate::layout::LauncherLayout::new(root).game_dir(folder);
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"dll").unwrap();
        let metadata = crate::installed_manifest::ManifestWriteMetadata {
            executable_name: "Warframe.x64.exe",
            supported_languages: &[],
            supported_graphics_drivers: &[],
            install_kind: crate::installed_manifest::INSTALL_KIND_CATALOG,
            sideload_required: None,
        };
        crate::installed_manifest::write_staged_manifest_with_metadata(
            &instance,
            "patch:41.0.7",
            "41.0.7",
            Some("dwmapi.dll"),
            "open-folder-fixture",
            "",
            &[],
            &metadata,
            None,
        )
        .unwrap();
    }

    #[test]
    fn open_instance_folder_only_resolves_validated_installed_builds() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let layout = crate::layout::LauncherLayout::new(root);
        assert_eq!(
            resolve_instance_folder_for_open(root, "41.0.7", true)
                .unwrap_err()
                .code,
            "runtime_not_ready"
        );
        write_open_folder_fixture(root, "41.0.7");
        assert_eq!(
            resolve_instance_folder_for_open(root, "41.0.7", false).unwrap(),
            layout.game_dir("41.0.7")
        );
        assert_eq!(
            resolve_instance_folder_for_open(root, "missing", false)
                .unwrap_err()
                .code,
            "instance_not_found"
        );
        std::fs::create_dir_all(layout.game_dir("no-manifest")).unwrap();
        assert_eq!(
            resolve_instance_folder_for_open(root, "no-manifest", false)
                .unwrap_err()
                .code,
            "installed_manifest_invalid"
        );
        for bad in [
            "",
            ".",
            "..",
            "../outside",
            r"..\outside",
            "41.0.7/..",
            r"Games\41.0.7",
            "CON",
        ] {
            assert_eq!(
                resolve_instance_folder_for_open(root, bad, false)
                    .unwrap_err()
                    .code,
                "invalid_instance_id",
                "{bad:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn open_instance_folder_rejects_a_game_junction_without_following_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_open_folder_fixture(&outside, "41.0.7");
        let layout = crate::layout::LauncherLayout::new(&root);
        std::fs::create_dir_all(layout.games_dir()).unwrap();
        let linked = layout.game_dir("41.0.7");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&linked)
            .arg(crate::layout::LauncherLayout::new(&outside).game_dir("41.0.7"))
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
        assert_eq!(
            resolve_instance_folder_for_open(&root, "41.0.7", false)
                .unwrap_err()
                .code,
            "invalid_instance_id"
        );
        assert!(
            crate::layout::LauncherLayout::new(&outside)
                .game_dir("41.0.7")
                .join("Warframe.x64.exe")
                .is_file(),
            "the junction target must stay untouched"
        );
    }
}
