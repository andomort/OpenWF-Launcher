//! Launcher-owned local session launch against a staged/runtime layout.
//!
//! This module deliberately exposes no arbitrary command execution to the web
//! view. Runtime/instance paths come from controlled application state; these
//! functions are the Rust boundary that a later Tauri command will wrap.

use std::fs;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Child as GameChild, Command as GameCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openwf_core::runtime::{
    ClientConfigError, LocalEndpoints, merge_external_client_config, merge_local_client_config,
    read_client_quick_settings, read_external_server_target,
};
use thiserror::Error;
use tokio::process::{Child as ServerChild, Command as ServerCommand};
use tokio::time::Instant;

use crate::hidden_console::CtrlCStatus;
use crate::layout::LauncherLayout;
use crate::live_guard::{describe_running_warframes, running_external_warframe_processes};
use crate::log_rotation::{RotatingLog, pump_reader_to_logs, wait_for_pump};
use crate::process_job::ProcessJob;
use crate::server_data::SERVER_CONFIG_ARGUMENT;

#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
pub const GRACEFUL_SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const CONSOLE_VIEWER_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][string]$LogPath)
$Host.UI.RawUI.WindowTitle = 'SpaceNinjaServer Live Log (closing does not stop server)'
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class OpenWfConsole {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
    public static FileStream Open() {
        SafeFileHandle handle = CreateFileW("CONOUT$", 0x40000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        if (handle.IsInvalid) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return new FileStream(handle, FileAccess.Write);
    }
}
'@
$stream = [OpenWfConsole]::Open()
$writer = [System.IO.StreamWriter]::new($stream, [System.Text.UTF8Encoding]::new($false))
$writer.AutoFlush = $true
$escape = [char]27
$position = [long]0
try {
    $writer.WriteLine('SpaceNinjaServer live log (closing this window does not stop the server; use Stop server in OpenWF-Launcher)')
    while ($true) {
        try {
            $file = [System.IO.FileStream]::new(
                $LogPath,
                [System.IO.FileMode]::Open,
                [System.IO.FileAccess]::Read,
                ([System.IO.FileShare]::ReadWrite -bor [System.IO.FileShare]::Delete)
            )
            if ($file.Length -lt $position) { $position = 0 }
            if ($file.Length -gt $position) {
                [void]$file.Seek($position, [System.IO.SeekOrigin]::Begin)
                $reader = [System.IO.StreamReader]::new($file, [System.Text.Encoding]::UTF8, $true, 4096, $true)
                $text = $reader.ReadToEnd()
                $position = $file.Position
                $reader.Dispose()
                $clean = $text -replace ([regex]::Escape($escape) + '\[[0-9;?]*[ -/]*[@-~]'), ''
                $writer.Write($clean)
                $writer.Flush()
            }
            $file.Dispose()
        } catch {
            Start-Sleep -Milliseconds 200
        }
        Start-Sleep -Milliseconds 150
    }
} finally {
    $writer.Dispose()
    $stream.Dispose()
}
"#;

#[derive(Debug, Clone, Copy)]
pub struct LaunchOptions {
    /// Show SpaceNinjaServer in its own console window. When false (default),
    /// stdout/stderr are appended to the runtime service logs instead.
    pub show_server_console: bool,
    /// Set only after the user was explicitly warned that this historical
    /// build requires the optional local Chat server.
    pub allow_missing_chat_server: bool,
    /// Start the bundled local SpaceNinjaServer. When false, launch only the
    /// game against the server configured in OpenWF\Client Config.json.
    pub start_local_server: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            show_server_console: false,
            allow_missing_chat_server: false,
            start_local_server: true,
        }
    }
}

#[derive(Debug)]
struct ServerFallbackGuard {
    launcher_root: PathBuf,
    armed: bool,
}

impl ServerFallbackGuard {
    fn apply(launcher_root: &Path, label: &str) -> Result<Self, LaunchError> {
        crate::server_data::apply_server_fallback_label(launcher_root, label)
            .map_err(|error| LaunchError::Prepare(error.to_string()))?;
        Ok(Self {
            launcher_root: launcher_root.to_path_buf(),
            armed: true,
        })
    }
}

impl Drop for ServerFallbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        // Serialized with save_server_settings by the server-config lock, so
        // teardown restoration and a user save cannot interleave.
        if let Err(error) = crate::server_data::recover_server_fallback_label(&self.launcher_root) {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "server.fallback_label_restore_failed",
                &[("error", detail.as_str())],
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServerExit {
    code: Option<i32>,
}

impl ServerExit {
    fn code(self) -> Option<i32> {
        self.code
    }
}

type ServerPipe = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// A launcher-owned SpaceNinjaServer child. Production launches use a hidden
/// Win32 console so the process can receive CTRL_C_EVENT without showing a
/// window; tests use a Tokio child directly.
#[derive(Debug)]
pub(crate) enum ServerProcess {
    #[cfg(windows)]
    Hidden(crate::hidden_console::ConsoleProcess),
    #[cfg(any(test, not(windows)))]
    Tokio(Box<ServerChild>),
}

impl ServerProcess {
    fn spawn_hidden_console<I, S>(
        executable: &Path,
        arguments: I,
        current_directory: &Path,
    ) -> io::Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        #[cfg(windows)]
        {
            crate::hidden_console::spawn_hidden_console(executable, arguments, current_directory)
                .map(Self::Hidden)
        }
        #[cfg(not(windows))]
        {
            let mut command = ServerCommand::new(executable);
            command
                .args(arguments)
                .current_dir(current_directory)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command.spawn().map(Self::from_tokio)
        }
    }

    #[cfg(any(test, not(windows)))]
    pub(crate) fn from_tokio(child: ServerChild) -> Self {
        Self::Tokio(Box::new(child))
    }

    pub(crate) fn id(&self) -> Option<u32> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => Some(process.id()),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => child.id(),
        }
    }

    pub(crate) fn raw_handle(&self) -> Option<RawHandle> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => Some(process.raw_handle()),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => child.raw_handle(),
        }
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ServerPipe> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => process
                .take_stdout()
                .map(|file| Box::new(tokio::fs::File::from_std(file)) as ServerPipe),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => child.stdout.take().map(|pipe| Box::new(pipe) as ServerPipe),
        }
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ServerPipe> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => process
                .take_stderr()
                .map(|file| Box::new(tokio::fs::File::from_std(file)) as ServerPipe),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => child.stderr.take().map(|pipe| Box::new(pipe) as ServerPipe),
        }
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ServerExit>> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => Ok(process
                .try_wait()?
                .map(|code| ServerExit { code: Some(code) })),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => Ok(child.try_wait()?.map(|status| ServerExit {
                code: status.code(),
            })),
        }
    }

    pub(crate) async fn kill(&mut self) -> io::Result<()> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => process.terminate(),
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => child.kill().await,
        }
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ServerExit> {
        match self {
            #[cfg(windows)]
            Self::Hidden(process) => loop {
                if let Some(code) = process.try_wait()? {
                    return Ok(ServerExit { code: Some(code) });
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            },
            #[cfg(any(test, not(windows)))]
            Self::Tokio(child) => {
                let status = child.wait().await?;
                Ok(ServerExit {
                    code: status.code(),
                })
            }
        }
    }
}

#[cfg(any(test, not(windows)))]
impl From<ServerChild> for ServerProcess {
    fn from(child: ServerChild) -> Self {
        Self::from_tokio(child)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerShutdownOutcome {
    Graceful,
    Forced,
}

async fn graceful_shutdown_server_with<F>(
    server: &mut ServerProcess,
    timeout: Duration,
    signal: F,
) -> ServerShutdownOutcome
where
    F: FnOnce(u32) -> io::Result<CtrlCStatus> + Send + 'static,
{
    match server.try_wait() {
        Ok(Some(_)) => return ServerShutdownOutcome::Graceful,
        Ok(None) => {}
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "server.shutdown_status_failed",
                &[("error", detail.as_str())],
            );
            return ServerShutdownOutcome::Forced;
        }
    }
    let Some(pid) = server.id() else {
        return ServerShutdownOutcome::Forced;
    };
    let pid_text = pid.to_string();
    let signalled = match tokio::task::spawn_blocking(move || signal(pid)).await {
        Ok(Ok(CtrlCStatus::Sent)) => true,
        Ok(Ok(CtrlCStatus::SkippedLauncherHasConsole)) => {
            crate::launcher_log::record_process(
                "INFO",
                "server.graceful_shutdown_skipped",
                &[
                    ("pid", pid_text.as_str()),
                    ("reason", "launcher_has_console"),
                ],
            );
            false
        }
        Ok(Err(error)) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "server.graceful_shutdown_signal_failed",
                &[("pid", pid_text.as_str()), ("error", detail.as_str())],
            );
            false
        }
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "server.graceful_shutdown_signal_failed",
                &[("pid", pid_text.as_str()), ("error", detail.as_str())],
            );
            false
        }
    };
    if !signalled {
        return ServerShutdownOutcome::Forced;
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match server.try_wait() {
            Ok(Some(_)) => return ServerShutdownOutcome::Graceful,
            Ok(None) => {}
            Err(error) => {
                let detail = error.to_string();
                crate::launcher_log::record_process(
                    "WARN",
                    "server.shutdown_status_failed",
                    &[("error", detail.as_str())],
                );
                break;
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(25))).await;
    }
    if matches!(server.try_wait(), Ok(Some(_))) {
        return ServerShutdownOutcome::Graceful;
    }

    let timeout_text = timeout.as_secs_f64().to_string();
    crate::launcher_log::record_process(
        "WARN",
        "server.graceful_shutdown_timeout",
        &[
            ("pid", pid_text.as_str()),
            ("timeout_seconds", timeout_text.as_str()),
            ("fallback", "forced_termination"),
        ],
    );
    ServerShutdownOutcome::Forced
}

async fn shutdown_server_with<F>(
    server: &mut ServerProcess,
    job: ProcessJob,
    timeout: Duration,
    signal: F,
) -> ServerShutdownOutcome
where
    F: FnOnce(u32) -> io::Result<CtrlCStatus> + Send + 'static,
{
    let outcome = graceful_shutdown_server_with(server, timeout, signal).await;
    // Drop the ownership job only after the graceful wait has finished. The
    // explicit kill/wait is a second safety net for any still-running child.
    drop(job);
    let _ = server.kill().await;
    let _ = server.wait().await;
    outcome
}

/// A launched game and its private local server, or a standalone local server
/// with no game child. The caller owns every child process.
#[derive(Debug)]
pub struct ManagedLaunch {
    game: Option<GameChild>,
    /// Separate ownership job for the game tree. Keeping it apart from the
    /// server job lets "Stop game (keep server)" terminate only Warframe.
    game_job: Option<ProcessJob>,
    server: Option<ServerProcess>,
    /// Stable process id captured when the server handle was created, even
    /// after the child has exited and its handle no longer reports an id.
    server_process_id: Option<u32>,
    /// PowerShell Get-Content viewer for the server log in visible-console mode.
    console_viewer: Option<ServerChild>,
    /// Live combined server output log used by the console viewer.
    console_log_path: Option<PathBuf>,
    pub profile_directory: PathBuf,
    /// Persistent SpaceNinjaServer database/config root, outside game versions.
    pub server_data_directory: PathBuf,
    /// Effective loopback HTTP port configured for this launch.
    http_port: Option<u16>,
    /// Effective loopback HTTPS port configured for this launch.
    https_port: Option<u16>,
    http_endpoint: Option<String>,
    https_endpoint: Option<String>,
    log_pumps: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    fallback_guard: Option<ServerFallbackGuard>,
    started_at: std::time::Instant,
    /// `None` while running, `Some(None)` when Windows reports no code.
    game_exit_code: Option<Option<i32>>,
    /// True when the game was attached to an already-running standalone
    /// server; a game exit then returns to standalone server-only mode.
    keep_server_after_game_exit: bool,
    /// Closing the last handle kills all remaining processes in this session,
    /// including when the launcher process itself exits unexpectedly.
    _job: ProcessJob,
}

impl ManagedLaunch {
    pub fn game_pid(&self) -> Option<u32> {
        self.game.as_ref().map(|game| game.id())
    }

    pub fn server_pid(&self) -> Option<u32> {
        self.server_process_id
    }

    /// True when this launch owns a bundled SpaceNinjaServer process.
    pub fn server_managed(&self) -> bool {
        self.server.is_some()
    }

    /// True when this launch owns SpaceNinjaServer without launching a game.
    pub fn server_only(&self) -> bool {
        self.server.is_some() && self.game.is_none()
    }

    pub fn keep_server_after_game_exit(&self) -> bool {
        self.keep_server_after_game_exit
    }

    #[cfg(test)]
    pub(crate) fn console_viewer_pid(&self) -> Option<u32> {
        self.console_viewer.as_ref().and_then(|viewer| viewer.id())
    }

    pub fn http_port(&self) -> Option<u16> {
        self.http_port
    }

    pub fn https_port(&self) -> Option<u16> {
        self.https_port
    }

    pub fn http_endpoint(&self) -> Option<&str> {
        self.http_endpoint.as_deref()
    }

    pub fn https_endpoint(&self) -> Option<&str> {
        self.https_endpoint.as_deref()
    }

    fn observe_game_exit(&mut self) {
        if self.game_exit_code.is_some() {
            return;
        }
        let Some(game) = self.game.as_mut() else {
            return;
        };
        if let Ok(Some(status)) = game.try_wait() {
            self.game_exit_code = Some(status.code());
        }
    }

    /// True while every owned process is still running: the game when this is
    /// a game session, and the SpaceNinjaServer child when one is managed.
    pub fn is_running(&mut self) -> bool {
        self.observe_game_exit();
        let game_running = self.game.is_none() || self.game_exit_code.is_none();
        let server_running = match self.server.as_mut() {
            Some(server) => matches!(server.try_wait(), Ok(None)),
            None => true,
        };
        game_running && server_running
    }

    /// True when this launch owns a SpaceNinjaServer child that has not exited.
    pub fn server_running(&mut self) -> bool {
        match self.server.as_mut() {
            Some(server) => matches!(server.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// True once the game child we own has exited, even if its server tree is
    /// still alive. This is the trigger for automatic session cleanup.
    pub fn game_exited(&mut self) -> bool {
        self.observe_game_exit();
        self.game.is_some() && self.game_exit_code.is_some()
    }

    pub fn game_exit_code(&mut self) -> Option<Option<i32>> {
        self.observe_game_exit();
        self.game_exit_code
    }

    pub fn game_uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Stop the game first, then request a bounded graceful SpaceNinjaServer
    /// shutdown before dropping the ownership job and forcing cleanup.
    pub async fn stop(self) {
        let _ = self
            .stop_with_server_shutdown(
                GRACEFUL_SERVER_SHUTDOWN_TIMEOUT,
                crate::hidden_console::request_ctrl_c,
            )
            .await;
    }

    async fn stop_with_server_shutdown<F>(
        self,
        timeout: Duration,
        signal: F,
    ) -> ServerShutdownOutcome
    where
        F: FnOnce(u32) -> io::Result<CtrlCStatus> + Send + 'static,
    {
        let ManagedLaunch {
            game,
            game_job,
            server,
            mut console_viewer,
            log_pumps: pumps,
            fallback_guard,
            _job: job,
            ..
        } = self;
        if let Some(mut game) = game {
            let _ = game.try_wait();
            let _ = game.kill();
            let _ = tokio::task::spawn_blocking(move || game.wait()).await;
        }
        drop(game_job);
        let outcome = if let Some(mut server) = server {
            shutdown_server_with(&mut server, job, timeout, signal).await
        } else {
            drop(job);
            ServerShutdownOutcome::Graceful
        };
        // Clean up the console viewer and log pumps after the server and job
        // so inherited pipe handles are closed and the pumps cannot hang.
        if let Some(mut viewer) = console_viewer.take() {
            let _ = viewer.kill().await;
            let _ = viewer.wait().await;
        }
        for task in pumps {
            wait_for_pump(task).await;
        }
        drop(fallback_guard);
        outcome
    }

    fn console_viewer_running(&mut self) -> bool {
        let Some(viewer) = self.console_viewer.as_mut() else {
            return false;
        };
        match viewer.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.console_viewer = None;
                false
            }
        }
    }

    fn ensure_console_viewer_with<F>(&mut self, spawn_viewer: F) -> Result<(), LaunchError>
    where
        F: FnOnce(&Path, &Path, &ProcessJob) -> Result<ServerChild, LaunchError>,
    {
        if self.console_viewer_running() {
            return Ok(());
        }
        let log_path = self.console_log_path.clone().ok_or_else(|| {
            LaunchError::Prepare(
                "the server log path is unavailable for the console viewer".to_owned(),
            )
        })?;
        let log_directory = log_path.parent().ok_or_else(|| {
            LaunchError::Prepare("the server log path has no parent directory".to_owned())
        })?;
        let viewer = spawn_viewer(log_directory, &log_path, &self._job)?;
        self.console_viewer = Some(viewer);
        Ok(())
    }

    fn ensure_console_viewer(&mut self) -> Result<(), LaunchError> {
        self.ensure_console_viewer_with(spawn_console_viewer)
    }

    fn record_console_viewer_restart_failure(&self, error: &LaunchError) {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "server.console_viewer_restart_failed",
            &[("error", detail.as_str())],
        );
    }

    /// Clean up an exited game and return ownership of the still-running
    /// SpaceNinjaServer, console viewer, and server job to standalone mode.
    pub(crate) fn transition_to_server_only_after_game_exit(&mut self) {
        drop(self.game.take());
        drop(self.game_job.take());
        self.fallback_guard = None;
        self.game_exit_code = None;
        self.profile_directory = PathBuf::new();
        self.started_at = std::time::Instant::now();
        if let Err(error) = self.ensure_console_viewer() {
            self.record_console_viewer_restart_failure(&error);
        }
    }

    /// Attach a freshly started standalone SpaceNinjaServer launch to a
    /// running client-only game session.
    ///
    /// The existing game ownership job is moved into `game_job` before the
    /// server's job becomes the session job, so stopping the game later never
    /// terminates the server. All validation happens before any mutation:
    /// on error the client-only launch is untouched and the caller's started
    /// server is cleaned up by its own job handle.
    pub(crate) fn attach_started_server(
        &mut self,
        mut started: ManagedLaunch,
    ) -> Result<(), LaunchError> {
        if self.game.is_none() || self.server.is_some() {
            return Err(LaunchError::Prepare(
                "only a running client-only game can accept a standalone server".to_owned(),
            ));
        }
        if !started.server_managed() || started.game.is_some() || started.game_job.is_some() {
            return Err(LaunchError::Prepare(
                "the server launch is not a standalone server-only launch".to_owned(),
            ));
        }
        if self.game_job.is_some() {
            return Err(LaunchError::Prepare(
                "the running client-only game already has a separate ownership job".to_owned(),
            ));
        }
        // Keep the game's kill-on-close job separate from the server's job.
        let game_job = std::mem::replace(&mut self._job, started._job);
        self.game_job = Some(game_job);
        self.server = started.server.take();
        self.server_process_id = started.server_process_id;
        self.console_viewer = started.console_viewer.take();
        self.console_log_path = started.console_log_path.take();
        self.http_port = started.http_port;
        self.https_port = started.https_port;
        self.http_endpoint = started.http_endpoint.take();
        self.https_endpoint = started.https_endpoint.take();
        self.log_pumps = std::mem::take(&mut started.log_pumps);
        self.keep_server_after_game_exit = true;
        Ok(())
    }

    async fn stop_game_and_keep_server_with<F>(
        &mut self,
        spawn_viewer: F,
    ) -> Result<(), LaunchError>
    where
        F: FnOnce(&Path, &Path, &ProcessJob) -> Result<ServerChild, LaunchError>,
    {
        self.keep_server_after_game_exit = true;
        let game = self.game.take();
        let game_job = self.game_job.take();
        drop(game_job);
        if let Some(mut game) = game {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = game.kill();
                let _ = game.wait();
            })
            .await;
        }
        self.fallback_guard = None;
        self.game_exit_code = None;
        self.profile_directory = PathBuf::new();
        self.started_at = std::time::Instant::now();
        if let Err(error) = self.ensure_console_viewer_with(spawn_viewer) {
            self.record_console_viewer_restart_failure(&error);
        }
        Ok(())
    }

    pub(crate) async fn stop_game_and_keep_server(&mut self) -> Result<(), LaunchError> {
        self.stop_game_and_keep_server_with(spawn_console_viewer)
            .await
    }
}

#[cfg(test)]
pub(crate) fn test_managed_launch<S: Into<ServerProcess>>(
    game: GameChild,
    server: S,
    viewer: Option<ServerChild>,
) -> ManagedLaunch {
    let server = server.into();
    let game_job = ProcessJob::kill_on_close().expect("test game job");
    game_job
        .assign(game.as_raw_handle())
        .expect("assign test game process");
    let job = ProcessJob::kill_on_close().expect("test server job");
    let server_process_id = server.id();
    job.assign(server.raw_handle().expect("test server handle"))
        .expect("assign test server process");
    if let Some(viewer) = &viewer {
        job.assign(viewer.raw_handle().expect("test viewer handle"))
            .expect("assign test viewer process");
    }
    ManagedLaunch {
        game: Some(game),
        game_job: Some(game_job),
        server: Some(server),
        server_process_id,
        console_viewer: viewer,
        console_log_path: None,
        profile_directory: PathBuf::from("test-profile"),
        server_data_directory: PathBuf::from("test-ServerData"),
        http_port: Some(18080),
        https_port: Some(18444),
        http_endpoint: Some("http://127.0.0.1:18080".to_owned()),
        https_endpoint: Some("https://127.0.0.1:18444".to_owned()),
        log_pumps: Vec::new(),
        fallback_guard: None,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        keep_server_after_game_exit: false,
        _job: job,
    }
}

#[cfg(test)]
pub(crate) fn test_client_only_launch(game: GameChild) -> ManagedLaunch {
    let job = ProcessJob::kill_on_close().expect("test process job");
    job.assign(game.as_raw_handle())
        .expect("assign test game process");
    ManagedLaunch {
        game: Some(game),
        game_job: None,
        server: None,
        server_process_id: None,
        console_viewer: None,
        console_log_path: None,
        profile_directory: PathBuf::from("test-profile"),
        server_data_directory: PathBuf::from("test-ServerData"),
        http_port: None,
        https_port: None,
        http_endpoint: None,
        https_endpoint: None,
        log_pumps: Vec::new(),
        fallback_guard: None,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        keep_server_after_game_exit: false,
        _job: job,
    }
}

#[cfg(test)]
pub(crate) fn test_server_only_launch<S: Into<ServerProcess>>(server: S) -> ManagedLaunch {
    let server = server.into();
    let server_process_id = server.id();
    let job = ProcessJob::kill_on_close().expect("test process job");
    job.assign(server.raw_handle().expect("test server handle"))
        .expect("assign test server process");
    ManagedLaunch {
        game: None,
        game_job: None,
        server: Some(server),
        server_process_id,
        console_viewer: None,
        console_log_path: None,
        profile_directory: PathBuf::new(),
        server_data_directory: PathBuf::from("test-ServerData"),
        http_port: Some(18080),
        https_port: Some(18444),
        http_endpoint: Some("http://127.0.0.1:18080".to_owned()),
        https_endpoint: Some("https://127.0.0.1:18444".to_owned()),
        log_pumps: Vec::new(),
        fallback_guard: None,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        keep_server_after_game_exit: false,
        _job: job,
    }
}

#[cfg(test)]
pub(crate) fn test_server_only_launch_with_viewer<S: Into<ServerProcess>>(
    server: S,
    viewer: ServerChild,
    console_log_path: PathBuf,
) -> ManagedLaunch {
    let mut launch = test_server_only_launch(server);
    launch
        ._job
        .assign(viewer.raw_handle().expect("test viewer handle"))
        .expect("assign test viewer process");
    launch.console_viewer = Some(viewer);
    launch.console_log_path = Some(console_log_path);
    launch
}

#[cfg(test)]
pub(crate) fn test_attached_game_launch<S: Into<ServerProcess>>(
    game: GameChild,
    server: S,
    viewer: Option<ServerChild>,
    console_log_path: Option<PathBuf>,
) -> ManagedLaunch {
    let mut launch = test_managed_launch(game, server, viewer);
    launch.keep_server_after_game_exit = true;
    launch.console_log_path = console_log_path;
    launch
}

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("runtime layout is incomplete: {0}")]
    InvalidLayout(String),
    #[error("The bundled local runtime is missing or damaged: {0}")]
    RuntimeInvalid(String),
    #[error(
        "Close live Warframe before launching OpenWF. Running OpenWF alongside live Warframe risks an account ban. Detected: {0}"
    )]
    LiveWarframeRunning(String),
    #[error("could not check for a running live Warframe client: {0}")]
    LiveGuard(String),
    #[error("invalid local client configuration: {0}")]
    Config(#[from] ClientConfigError),
    #[error("failed to prepare local launch: {0}")]
    Prepare(String),
    #[error("{message}")]
    ServerExited {
        exit_code: Option<i32>,
        message: String,
        vc_redist_missing: bool,
    },
    #[error("SpaceNinjaServer did not answer on its local HTTP endpoint within {0} seconds")]
    ServerTimeout(u64),
    #[error("Warframe client could not be started: {0}")]
    GameStart(String),
    #[error("{0}")]
    ChatServerRequired(String),
}

fn require_file(path: &Path, label: &str) -> Result<(), LaunchError> {
    if !path.is_file() {
        return Err(LaunchError::InvalidLayout(format!(
            "missing {label}: {}",
            path.display()
        )));
    }
    Ok(())
}

fn require_directory(path: &Path, label: &str) -> Result<(), LaunchError> {
    if !path.is_dir() {
        return Err(LaunchError::InvalidLayout(format!(
            "missing {label}: {}",
            path.display()
        )));
    }
    Ok(())
}

fn ensure_normal_launch_directory(
    path: &Path,
    label: &str,
    create: bool,
) -> Result<(), LaunchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            Ok(())
        }
        Ok(_) => Err(LaunchError::InvalidLayout(format!(
            "{label} is not a normal directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Err(LaunchError::InvalidLayout(format!(
                    "missing {label}: {}",
                    path.display()
                )));
            }
            fs::create_dir(path)
                .map_err(|error| LaunchError::Prepare(format!("create {label}: {error}")))?;
            match fs::symlink_metadata(path) {
                Ok(metadata)
                    if metadata.file_type().is_dir()
                        && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
                {
                    Ok(())
                }
                Ok(_) => Err(LaunchError::InvalidLayout(format!(
                    "{label} is not a normal directory: {}",
                    path.display()
                ))),
                Err(error) => Err(LaunchError::InvalidLayout(format!(
                    "inspect {label}: {error}"
                ))),
            }
        }
        Err(error) => Err(LaunchError::InvalidLayout(format!(
            "inspect {label}: {error}"
        ))),
    }
}

fn read_normal_launch_config(path: &Path) -> Result<Option<Vec<u8>>, LaunchError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            fs::read(path).map(Some).map_err(|error| {
                LaunchError::Prepare(format!("read existing client config: {error}"))
            })
        }
        Ok(_) => Err(LaunchError::InvalidLayout(format!(
            "Client Config.json is not a normal file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(LaunchError::InvalidLayout(format!(
            "inspect Client Config.json: {error}"
        ))),
    }
}

fn prepare_launch_config_target(
    instance_directory: &Path,
    profile_directory: &Path,
) -> Result<(PathBuf, Option<Vec<u8>>), LaunchError> {
    ensure_normal_launch_directory(instance_directory, "installed build directory", false)?;
    if !profile_directory.is_absolute() {
        return Err(LaunchError::InvalidLayout(
            "profile directory must be absolute".to_owned(),
        ));
    }
    fs::create_dir_all(profile_directory)
        .map_err(|error| LaunchError::Prepare(format!("create profile directory: {error}")))?;
    let openwf = instance_directory.join("OpenWF");
    ensure_normal_launch_directory(&openwf, "OpenWF directory", true)?;
    let config_path = openwf.join("Client Config.json");
    let existing = read_normal_launch_config(&config_path)?;
    Ok((config_path, existing))
}

fn validate_launch_instance_files(
    instance_directory: &Path,
) -> Result<
    (
        crate::installed_manifest::InstalledManifest,
        Option<crate::user_install_import::SpecialRuntime>,
    ),
    LaunchError,
> {
    ensure_normal_launch_directory(instance_directory, "installed build directory", false)?;
    let manifest =
        crate::installed_manifest::load_manifest(instance_directory).map_err(|error| {
            LaunchError::InvalidLayout(format!("installed integrity record: {error}"))
        })?;
    require_file(
        &instance_directory.join(&manifest.executable_name),
        "game executable",
    )?;
    if let Some(dll) = manifest.bootstrapper_dll.as_deref() {
        require_file(&instance_directory.join(dll), "Bootstrapper DLL")?;
    }
    let special_runtime = crate::user_install_import::special_runtime_for(
        &manifest.catalog_id,
        &manifest.target_version,
    )
    .map_err(LaunchError::InvalidLayout)?;
    if let Some(runtime) = &special_runtime {
        for file in &runtime.files {
            require_file(&instance_directory.join(&file.name), &runtime.label)?;
        }
    }
    Ok((manifest, special_runtime.cloned()))
}

fn render_runtime_argument(
    argument: &str,
    server_host: &str,
    http_port: u16,
    language: &str,
    fullscreen: &str,
) -> String {
    argument
        .replace("{httpPort}", &http_port.to_string())
        .replace("{language}", language)
        .replace("{fullscreen}", fullscreen)
        .replace("{serverHost}", server_host)
        .replace("http://127.0.0.1:", &format!("http://{server_host}:"))
}

/// Validate paths and merge only the launcher-owned Bootstrapper routing
/// settings. Existing manual preferences and the stored autologin hash are
/// preserved; an unchanged file is not written or reformatted.
pub struct LaunchGameConfiguration {
    pub endpoints: LocalEndpoints,
    pub arguments: Vec<String>,
    pub executable_name: String,
}

/// Validated routing and arguments for a client-only launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalGameConfiguration {
    pub server_host: String,
    pub http_port: u16,
    pub arguments: Vec<String>,
    pub executable_name: String,
}

/// Validate launch files, merge local routing, and resolve any explicit
/// historical launch arguments without starting a process.
pub fn prepare_game_launch(
    instance_directory: &Path,
    profile_directory: &Path,
    http_port: u16,
    https_port: u16,
) -> Result<LaunchGameConfiguration, LaunchError> {
    let (manifest, special_runtime) = validate_launch_instance_files(instance_directory)?;
    let (config_path, existing) =
        prepare_launch_config_target(instance_directory, profile_directory)?;
    let endpoints = LocalEndpoints::loopback(http_port, https_port)?;
    let merged = merge_local_client_config(existing.as_deref(), profile_directory, &endpoints)?;
    if merged.changed {
        crate::file_ops::atomic_write(&config_path, &merged.bytes)
            .map_err(|error| LaunchError::Prepare(format!("write client config: {error}")))?;
    }
    let mut arguments =
        crate::legacy_fixes::game_arguments(&manifest.catalog_id, endpoints.http_port)
            .map_err(LaunchError::InvalidLayout)?;
    if let Some(runtime) = special_runtime {
        if runtime.launch_arguments.is_empty() {
            arguments.push("-owfServerHost:127.0.0.1".to_owned());
            arguments.push(format!("-owfHttpPort:{}", endpoints.http_port));
        } else {
            let settings = read_client_quick_settings(Some(&merged.bytes))?;
            let raw: serde_json::Value = serde_json::from_slice(&merged.bytes)
                .map_err(|error| ClientConfigError::InvalidJson(error.to_string()))?;
            let explicit_language = raw
                .get("fallback_language")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            let language = if explicit_language {
                settings.fallback_language.clone()
            } else {
                "ru".to_owned()
            };
            let fullscreen = if settings.fallback_window_mode == 1 {
                "1"
            } else {
                "0"
            };
            arguments.extend(runtime.launch_arguments.iter().map(|argument| {
                render_runtime_argument(
                    argument,
                    &endpoints.server_host,
                    endpoints.http_port,
                    &language,
                    fullscreen,
                )
            }));
        }
    }
    Ok(LaunchGameConfiguration {
        endpoints,
        arguments,
        executable_name: manifest.executable_name,
    })
}

/// Validate an installed build and prepare a client-only launch without
/// reading or changing local SpaceNinjaServer, ServerData, or game saves.
/// Only `forced_profile_dir` is managed in Client Config.json; the user's
/// remote server host, ports, autologin data, and all other keys stay intact.
pub(crate) fn prepare_external_game_launch(
    instance_directory: &Path,
    profile_directory: &Path,
) -> Result<ExternalGameConfiguration, LaunchError> {
    let (manifest, special_runtime) = validate_launch_instance_files(instance_directory)?;
    let (config_path, existing) =
        prepare_launch_config_target(instance_directory, profile_directory)?;
    let merged = merge_external_client_config(existing.as_deref(), profile_directory)?;
    if merged.changed {
        crate::file_ops::atomic_write(&config_path, &merged.bytes)
            .map_err(|error| LaunchError::Prepare(format!("write client config: {error}")))?;
    }
    let target = read_external_server_target(Some(&merged.bytes))?;
    let mut arguments = crate::legacy_fixes::game_arguments_for_host(
        &manifest.catalog_id,
        &target.server_host,
        target.http_port,
    )
    .map_err(LaunchError::InvalidLayout)?;
    if let Some(runtime) = special_runtime {
        if runtime.launch_arguments.is_empty() {
            arguments.push(format!("-owfServerHost:{}", target.server_host));
            arguments.push(format!("-owfHttpPort:{}", target.http_port));
        } else {
            let settings = read_client_quick_settings(Some(&merged.bytes))?;
            let raw: serde_json::Value = serde_json::from_slice(&merged.bytes)
                .map_err(|error| ClientConfigError::InvalidJson(error.to_string()))?;
            let explicit_language = raw
                .get("fallback_language")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            let language = if explicit_language {
                settings.fallback_language.clone()
            } else {
                "ru".to_owned()
            };
            let fullscreen = if settings.fallback_window_mode == 1 {
                "1"
            } else {
                "0"
            };
            arguments.extend(runtime.launch_arguments.iter().map(|argument| {
                render_runtime_argument(
                    argument,
                    &target.server_host,
                    target.http_port,
                    &language,
                    fullscreen,
                )
            }));
        }
    }
    Ok(ExternalGameConfiguration {
        server_host: target.server_host,
        http_port: target.http_port,
        arguments,
        executable_name: manifest.executable_name,
    })
}

pub fn prepare_client_config(
    instance_directory: &Path,
    profile_directory: &Path,
    http_port: u16,
    https_port: u16,
) -> Result<LocalEndpoints, LaunchError> {
    Ok(
        prepare_game_launch(instance_directory, profile_directory, http_port, https_port)?
            .endpoints,
    )
}

/// Explain, before any process starts, why a chat-dependent historical build
/// needs the optional service installed and enabled. None means no warning.
pub fn chat_server_warning(
    launcher_root: &Path,
    manifest: &crate::installed_manifest::InstalledManifest,
) -> Option<String> {
    if !crate::legacy_fixes::requires_chat_server(&manifest.catalog_id).unwrap_or(false) {
        return None;
    }
    let installed = crate::optional_services::service_is_installed(
        launcher_root,
        crate::optional_services::ServiceId::Chat,
    );
    let enabled = crate::server_data::read_server_settings(launcher_root)
        .map(|settings| settings.chat_enabled)
        .unwrap_or(false);
    if installed && enabled {
        return None;
    }
    let problem = match (installed, enabled) {
        (false, true) => {
            "is enabled in Config but its verified service files and certificates are not installed"
        }
        (true, false) => "is installed but is not enabled in Config",
        _ => "is not installed or enabled in Config",
    };
    Some(format!(
        "Warframe {} needs the optional Chat server to avoid random crashes. The Chat server {problem}. Install or enable it in Config before playing, or continue at your own risk.",
        manifest.target_version
    ))
}

/// Check the live guard, start SpaceNinjaServer, wait for HTTP readiness, then
/// start the staged Warframe executable. No other process is ever terminated.
pub async fn launch_local(
    instance_directory: &Path,
    profile_directory: &Path,
    node_executable: &Path,
    server_directory: &Path,
    log_directory: &Path,
    readiness_timeout: Duration,
) -> Result<ManagedLaunch, LaunchError> {
    launch_local_with_options(
        instance_directory,
        profile_directory,
        node_executable,
        server_directory,
        log_directory,
        readiness_timeout,
        LaunchOptions::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn launch_local_with_options(
    instance_directory: &Path,
    profile_directory: &Path,
    node_executable: &Path,
    server_directory: &Path,
    log_directory: &Path,
    readiness_timeout: Duration,
    options: LaunchOptions,
) -> Result<ManagedLaunch, LaunchError> {
    let launcher_root = server_directory
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| {
            LaunchError::Prepare(
                "server directory is not <launcher>\\OpenWF-Core\\SpaceNinjaServer".to_owned(),
            )
        })?;
    if server_directory != LauncherLayout::new(launcher_root).server_dir() {
        return Err(LaunchError::Prepare(
            "server directory is not <launcher>\\OpenWF-Core\\SpaceNinjaServer".to_owned(),
        ));
    }
    let running = running_external_warframe_processes(launcher_root)
        .map_err(|error| LaunchError::LiveGuard(error.to_string()))?;
    if !running.is_empty() {
        return Err(LaunchError::LiveWarframeRunning(
            describe_running_warframes(&running),
        ));
    }
    if !options.start_local_server {
        let external = prepare_external_game_launch(instance_directory, profile_directory)?;
        let job = ProcessJob::kill_on_close().map_err(|error| {
            LaunchError::Prepare(format!("create process ownership job: {error}"))
        })?;
        let game = spawn_game_for_job(
            instance_directory,
            &external.executable_name,
            &external.arguments,
            &job,
        )
        .await?;
        return Ok(ManagedLaunch {
            game: Some(game),
            game_job: None,
            server: None,
            server_process_id: None,
            console_viewer: None,
            console_log_path: None,
            profile_directory: profile_directory.to_owned(),
            server_data_directory: LauncherLayout::new(launcher_root).server_data_dir(),
            http_port: None,
            https_port: None,
            http_endpoint: None,
            https_endpoint: None,
            log_pumps: Vec::new(),
            fallback_guard: None,
            started_at: std::time::Instant::now(),
            game_exit_code: None,
            keep_server_after_game_exit: false,
            _job: job,
        });
    }
    crate::server_data::recover_server_fallback_label(launcher_root)
        .map_err(|error| LaunchError::Prepare(error.to_string()))?;
    require_file(node_executable, "bundled Node executable")?;
    require_directory(server_directory, "SpaceNinjaServer directory")?;
    require_file(
        &server_directory.join("config.json"),
        "SpaceNinjaServer config",
    )?;
    require_file(
        &server_directory.join("src").join("index.ts"),
        "SpaceNinjaServer raw entry",
    )?;
    fs::create_dir_all(log_directory)
        .map_err(|error| LaunchError::Prepare(format!("create log directory: {error}")))?;
    let server_data = crate::server_data::prepare(launcher_root, server_directory)
        .map_err(|error| LaunchError::Prepare(error.to_string()))?;
    let launch_manifest =
        crate::installed_manifest::load_manifest(instance_directory).map_err(|error| {
            LaunchError::InvalidLayout(format!("installed integrity record: {error}"))
        })?;
    let fallback_label = crate::user_install_import::server_fallback_build_label(
        &launch_manifest.catalog_id,
        &launch_manifest.target_version,
    )
    .map_err(LaunchError::InvalidLayout)?;
    let fallback_guard = fallback_label
        .as_deref()
        .map(|label| ServerFallbackGuard::apply(launcher_root, label))
        .transpose()?;

    let launch_configuration = prepare_game_launch(
        instance_directory,
        profile_directory,
        server_data.http_port,
        server_data.https_port,
    )?;
    if !options.allow_missing_chat_server {
        let manifest =
            crate::installed_manifest::load_manifest(instance_directory).map_err(|error| {
                LaunchError::InvalidLayout(format!("installed integrity record: {error}"))
            })?;
        if let Some(warning) = chat_server_warning(launcher_root, &manifest) {
            return Err(LaunchError::ChatServerRequired(warning));
        }
    }
    let started = spawn_managed_server(
        server_directory,
        log_directory,
        node_executable,
        server_data.http_port,
        server_data.https_port,
        readiness_timeout,
        options.show_server_console,
    )
    .await?;
    let game_job = match ProcessJob::kill_on_close() {
        Ok(job) => job,
        Err(error) => {
            started.stop().await;
            return Err(LaunchError::Prepare(format!(
                "create game ownership job: {error}"
            )));
        }
    };
    let game = match spawn_game_for_job(
        instance_directory,
        &launch_configuration.executable_name,
        &launch_configuration.arguments,
        &game_job,
    )
    .await
    {
        Ok(game) => game,
        Err(error) => {
            started.stop().await;
            return Err(error);
        }
    };

    let server_process_id = started.server.id();
    Ok(ManagedLaunch {
        game: Some(game),
        game_job: Some(game_job),
        server: Some(started.server),
        server_process_id,
        console_viewer: started.console_viewer,
        console_log_path: Some(started.console_log_path),
        profile_directory: profile_directory.to_owned(),
        server_data_directory: server_data.data_root,
        http_port: Some(started.http_port),
        https_port: Some(started.https_port),
        http_endpoint: Some(started.http_endpoint),
        https_endpoint: Some(started.https_endpoint),
        log_pumps: started.log_pumps,
        fallback_guard,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        keep_server_after_game_exit: false,
        _job: started.job,
    })
}

/// Start only the bundled SpaceNinjaServer, without a game client. The server
/// config, runtime verification, optional console viewer, and HTTP readiness
/// check match a normal local launch.
pub async fn launch_server_only_with_options(
    server_directory: &Path,
    log_directory: &Path,
    node_executable: &Path,
    readiness_timeout: Duration,
    options: LaunchOptions,
) -> Result<ManagedLaunch, LaunchError> {
    let launcher_root = server_directory
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| {
            LaunchError::Prepare(
                "server directory is not <launcher>\\OpenWF-Core\\SpaceNinjaServer".to_owned(),
            )
        })?;
    if server_directory != LauncherLayout::new(launcher_root).server_dir() {
        return Err(LaunchError::Prepare(
            "server directory is not <launcher>\\OpenWF-Core\\SpaceNinjaServer".to_owned(),
        ));
    }
    crate::server_data::recover_server_fallback_label(launcher_root)
        .map_err(|error| LaunchError::Prepare(error.to_string()))?;
    require_file(node_executable, "bundled Node executable")?;
    require_directory(server_directory, "SpaceNinjaServer directory")?;
    require_file(
        &server_directory.join("config.json"),
        "SpaceNinjaServer config",
    )?;
    require_file(
        &server_directory.join("src").join("index.ts"),
        "SpaceNinjaServer raw entry",
    )?;
    let verify_root = launcher_root.to_path_buf();
    tokio::task::spawn_blocking(move || crate::runtime_manifest::verify_runtime(&verify_root))
        .await
        .map_err(|error| {
            LaunchError::Prepare(format!(
                "runtime verification stopped unexpectedly: {error}"
            ))
        })?
        .map_err(|error| LaunchError::RuntimeInvalid(error.to_string()))?;
    fs::create_dir_all(log_directory)
        .map_err(|error| LaunchError::Prepare(format!("create log directory: {error}")))?;
    let server_data = crate::server_data::prepare(launcher_root, server_directory)
        .map_err(|error| LaunchError::Prepare(error.to_string()))?;
    let started = spawn_managed_server(
        server_directory,
        log_directory,
        node_executable,
        server_data.http_port,
        server_data.https_port,
        readiness_timeout,
        options.show_server_console,
    )
    .await?;
    let server_process_id = started.server.id();
    Ok(ManagedLaunch {
        game: None,
        game_job: None,
        server: Some(started.server),
        server_process_id,
        console_viewer: started.console_viewer,
        console_log_path: Some(started.console_log_path),
        profile_directory: PathBuf::new(),
        server_data_directory: server_data.data_root,
        http_port: Some(started.http_port),
        https_port: Some(started.https_port),
        http_endpoint: Some(started.http_endpoint),
        https_endpoint: Some(started.https_endpoint),
        log_pumps: started.log_pumps,
        fallback_guard: None,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        keep_server_after_game_exit: false,
        _job: started.job,
    })
}

/// Attach a game to an already-running standalone SpaceNinjaServer without
/// starting, restarting, or reconfiguring the server. The game gets its own
/// ownership job so it can be stopped while the server remains alive.
pub async fn attach_game_to_existing_server(
    launch: &mut ManagedLaunch,
    launcher_root: &Path,
    instance_directory: &Path,
    profile_directory: &Path,
    allow_missing_chat_server: bool,
) -> Result<(), LaunchError> {
    if !launch.server_only() {
        return Err(LaunchError::Prepare(
            "the active session is not a standalone SpaceNinjaServer".to_owned(),
        ));
    }
    if !launch.is_running() {
        return Err(LaunchError::Prepare(
            "the standalone SpaceNinjaServer is no longer running".to_owned(),
        ));
    }
    let running = running_external_warframe_processes(launcher_root)
        .map_err(|error| LaunchError::LiveGuard(error.to_string()))?;
    if !running.is_empty() {
        return Err(LaunchError::LiveWarframeRunning(
            describe_running_warframes(&running),
        ));
    }
    let http_port = launch.http_port().ok_or_else(|| {
        LaunchError::Prepare("the standalone SpaceNinjaServer HTTP port is unavailable".to_owned())
    })?;
    let https_port = launch.https_port().ok_or_else(|| {
        LaunchError::Prepare("the standalone SpaceNinjaServer HTTPS port is unavailable".to_owned())
    })?;
    let manifest =
        crate::installed_manifest::load_manifest(instance_directory).map_err(|error| {
            LaunchError::InvalidLayout(format!("installed integrity record: {error}"))
        })?;
    if !allow_missing_chat_server
        && let Some(warning) = chat_server_warning(launcher_root, &manifest)
    {
        return Err(LaunchError::ChatServerRequired(warning));
    }
    let fallback_label = crate::user_install_import::server_fallback_build_label(
        &manifest.catalog_id,
        &manifest.target_version,
    )
    .map_err(LaunchError::InvalidLayout)?;
    let launch_configuration =
        prepare_game_launch(instance_directory, profile_directory, http_port, https_port)?;
    let fallback_guard = fallback_label
        .as_deref()
        .map(|label| ServerFallbackGuard::apply(launcher_root, label))
        .transpose()?;
    if !launch.is_running() {
        return Err(LaunchError::Prepare(
            "the standalone SpaceNinjaServer stopped before the game could start".to_owned(),
        ));
    }
    let game_job = ProcessJob::kill_on_close()
        .map_err(|error| LaunchError::Prepare(format!("create game ownership job: {error}")))?;
    let game = spawn_game_for_job(
        instance_directory,
        &launch_configuration.executable_name,
        &launch_configuration.arguments,
        &game_job,
    )
    .await?;
    launch.game = Some(game);
    launch.game_job = Some(game_job);
    launch.profile_directory = profile_directory.to_owned();
    launch.fallback_guard = fallback_guard;
    launch.keep_server_after_game_exit = true;
    launch.game_exit_code = None;
    launch.started_at = std::time::Instant::now();
    Ok(())
}

struct StartedServer {
    job: ProcessJob,
    server: ServerProcess,
    console_viewer: Option<ServerChild>,
    console_log_path: PathBuf,
    log_pumps: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    http_port: u16,
    https_port: u16,
    http_endpoint: String,
    https_endpoint: String,
}

impl StartedServer {
    async fn stop(self) {
        let StartedServer {
            job,
            mut server,
            mut console_viewer,
            log_pumps,
            ..
        } = self;
        let _ = shutdown_server_with(
            &mut server,
            job,
            GRACEFUL_SERVER_SHUTDOWN_TIMEOUT,
            crate::hidden_console::request_ctrl_c,
        )
        .await;
        if let Some(mut viewer) = console_viewer.take() {
            let _ = viewer.kill().await;
            let _ = viewer.wait().await;
        }
        for task in log_pumps {
            wait_for_pump(task).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_managed_server(
    server_directory: &Path,
    log_directory: &Path,
    node_executable: &Path,
    http_port: u16,
    https_port: u16,
    readiness_timeout: Duration,
    show_server_console: bool,
) -> Result<StartedServer, LaunchError> {
    let job = ProcessJob::kill_on_close()
        .map_err(|error| LaunchError::Prepare(format!("create process ownership job: {error}")))?;
    let console_log_path = log_directory.join("server.log");
    let stderr_log_path = log_directory.join("sns-service.stderr.log");
    let (stdout_logs, stderr_logs) = if show_server_console {
        // Node writes to a fresh log for this launch. A console-subsystem
        // PowerShell viewer tails that log in a new console, so output is both
        // visible and retained. Redirecting Node to the new console directly
        // inherited unusable standard handles from the GUI process (blank window).
        let output = RotatingLog::open_fresh(&console_log_path).map_err(|error| {
            LaunchError::Prepare(format!("open {}: {error}", console_log_path.display()))
        })?;
        let shared = Arc::new(Mutex::new(output));
        (vec![shared.clone()], vec![shared])
    } else {
        let combined = Arc::new(Mutex::new(
            RotatingLog::open(&console_log_path)
                .map_err(|error| LaunchError::Prepare(format!("open server log: {error}")))?,
        ));
        let stdout = Arc::new(Mutex::new(
            RotatingLog::open(&log_directory.join("sns-service.stdout.log")).map_err(|error| {
                LaunchError::Prepare(format!("open server stdout log: {error}"))
            })?,
        ));
        let stderr = Arc::new(Mutex::new(RotatingLog::open(&stderr_log_path).map_err(
            |error| LaunchError::Prepare(format!("open server stderr log: {error}")),
        )?));
        (vec![combined.clone(), stdout], vec![combined, stderr])
    };
    // Node always owns a hidden console so CTRL_C_EVENT can reach it for a
    // graceful shutdown. Visible-console mode uses a separate PowerShell
    // viewer that tails server.log instead of sharing Node's console.
    let mut server = ServerProcess::spawn_hidden_console(
        node_executable,
        [
            "--experimental-strip-types",
            "src/index.ts",
            "--configPath",
            SERVER_CONFIG_ARGUMENT,
        ],
        server_directory,
    )
    .map_err(|error| LaunchError::Prepare(format!("start SpaceNinjaServer: {error}")))?;
    let Some(server_handle) = server.raw_handle() else {
        let _ = server.kill().await;
        let _ = server.wait().await;
        return Err(LaunchError::Prepare(
            "server process has no handle for ownership job".to_owned(),
        ));
    };
    if let Err(error) = job.assign(server_handle) {
        let _ = server.kill().await;
        let _ = server.wait().await;
        return Err(LaunchError::Prepare(format!(
            "assign server to ownership job: {error}"
        )));
    }
    let mut log_pumps = Vec::new();
    if let Some(stdout) = server.take_stdout() {
        log_pumps.push(tokio::spawn(pump_reader_to_logs(stdout, stdout_logs)));
    }
    if let Some(stderr) = server.take_stderr() {
        log_pumps.push(tokio::spawn(pump_reader_to_logs(stderr, stderr_logs)));
    }
    let console_viewer = if show_server_console {
        let viewer = spawn_console_viewer(log_directory, &console_log_path, &job);
        match viewer {
            Ok(viewer) => Some(viewer),
            Err(error) => {
                let _ = server.kill().await;
                let _ = server.wait().await;
                return Err(error);
            }
        }
    } else {
        None
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|error| LaunchError::Prepare(format!("HTTP readiness client: {error}")))?;
    let http_endpoint = format!("http://127.0.0.1:{http_port}");
    let exit_log_path = if show_server_console {
        &console_log_path
    } else {
        &stderr_log_path
    };
    await_server(
        &mut server,
        &client,
        &http_endpoint,
        readiness_timeout,
        &mut log_pumps,
        exit_log_path,
    )
    .await?;
    Ok(StartedServer {
        job,
        server,
        console_viewer,
        console_log_path,
        log_pumps,
        http_port,
        https_port,
        http_endpoint,
        https_endpoint: format!("https://127.0.0.1:{https_port}"),
    })
}

async fn spawn_game_for_job(
    instance_directory: &Path,
    executable_name: &str,
    arguments: &[String],
    job: &ProcessJob,
) -> Result<GameChild, LaunchError> {
    let game_executable = instance_directory.join(executable_name);
    let mut game_command = GameCommand::new(&game_executable);
    game_command
        .args(arguments)
        .current_dir(instance_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let game = game_command
        .spawn()
        .map_err(|error| LaunchError::GameStart(error.to_string()))?;
    if let Err(error) = job.assign(game.as_raw_handle()) {
        let mut game = game;
        let _ = game.kill();
        let _ = tokio::task::spawn_blocking(move || game.wait()).await;
        return Err(LaunchError::Prepare(format!(
            "assign game to ownership job: {error}"
        )));
    }
    Ok(game)
}

pub(crate) fn spawn_console_viewer(
    log_directory: &Path,
    log_path: &Path,
    job: &ProcessJob,
) -> Result<ServerChild, LaunchError> {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    require_file(&powershell, "Windows PowerShell console viewer")?;
    let script = log_directory.join("openwf-console-viewer.ps1");
    fs::write(&script, CONSOLE_VIEWER_SCRIPT)
        .map_err(|error| LaunchError::Prepare(format!("write console viewer script: {error}")))?;
    let mut command = ServerCommand::new(&powershell);
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg("-LogPath")
        .arg(log_path)
        .creation_flags(CREATE_NEW_CONSOLE);
    let mut viewer = command
        .spawn()
        .map_err(|error| LaunchError::Prepare(format!("start server console viewer: {error}")))?;
    let Some(handle) = viewer.raw_handle() else {
        let _ = viewer.start_kill();
        return Err(LaunchError::Prepare(
            "console viewer has no handle for ownership job".to_owned(),
        ));
    };
    if let Err(error) = job.assign(handle) {
        let _ = viewer.start_kill();
        return Err(LaunchError::Prepare(format!(
            "assign console viewer to ownership job: {error}"
        )));
    }
    Ok(viewer)
}

async fn await_server(
    server: &mut ServerProcess,
    client: &reqwest::Client,
    http_endpoint: &str,
    timeout: Duration,
    log_pumps: &mut Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    exit_log_path: &Path,
) -> Result<(), LaunchError> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = server
            .try_wait()
            .map_err(|error| LaunchError::Prepare(format!("query server status: {error}")))?
        {
            drain_log_pumps(log_pumps).await;
            let log_text = read_server_exit_log(exit_log_path);
            return Err(classify_server_exit(status.code(), &log_text));
        }
        if let Ok(response) = client.get(http_endpoint).send().await
            && response.status().is_success()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = server.kill().await;
            let _ = server.wait().await;
            drain_log_pumps(log_pumps).await;
            return Err(LaunchError::ServerTimeout(timeout.as_secs()));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

const SERVER_EXIT_TAIL_LINES: usize = 40;
const SERVER_EXIT_LOG_TAIL_BYTES: usize = 64 * 1024;
const MAX_SERVER_ERROR_LINE_CHARS: usize = 240;

/// Wait briefly for the stdout/stderr pumps to reach EOF after the server has
/// already exited, so the diagnostic sees the entire final error.
async fn drain_log_pumps(pumps: &mut Vec<tokio::task::JoinHandle<std::io::Result<()>>>) {
    let tasks = std::mem::take(pumps);
    let deadline = Instant::now() + Duration::from_millis(750);
    for mut task in tasks {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            task.abort();
            continue;
        }
        if tokio::time::timeout(remaining, &mut task).await.is_err() {
            task.abort();
        }
    }
}

fn read_server_exit_log(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(SERVER_EXIT_LOG_TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn clean_server_log_line(line: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(line.len());
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            match characters.peek().copied() {
                Some('[') => {
                    characters.next();
                    for code in characters.by_ref() {
                        if ('@'..='~').contains(&code) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    characters.next();
                    for code in characters.by_ref() {
                        if code == '\u{7}' || code == '\u{1b}' {
                            break;
                        }
                    }
                }
                Some(_) => {
                    characters.next();
                }
                None => {}
            }
        } else if !character.is_control() || character == '\t' {
            cleaned.push(character);
        }
    }
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || compact.starts_with("Node.js v") {
        None
    } else {
        Some(compact)
    }
}

fn server_exit_tail_lines(log_text: &str) -> Vec<String> {
    let lines = log_text
        .lines()
        .filter_map(clean_server_log_line)
        .collect::<Vec<_>>();
    let start = lines.len().saturating_sub(SERVER_EXIT_TAIL_LINES);
    lines[start..].to_vec()
}

fn looks_like_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "error",
        "failed",
        "failure",
        "fatal",
        "exception",
        "cannot",
        "can't",
        "unable",
        "not found",
        "exited with",
        "exit code",
        "unhandled",
        "enoent",
        "err!",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

fn concise_error_line(line: &str) -> String {
    if line.chars().count() <= MAX_SERVER_ERROR_LINE_CHARS {
        line.to_owned()
    } else {
        let prefix = line
            .chars()
            .take(MAX_SERVER_ERROR_LINE_CHARS)
            .collect::<String>();
        format!("{prefix}...")
    }
}

fn log_line_indicates_vc_redist_failure(lines: &[String]) -> bool {
    let joined = lines.join("\n").to_ascii_lowercase();
    [
        "3221225781",
        "0xc0000135",
        "-1073741515",
        "status_dll_not_found",
        "vc_redist",
    ]
    .iter()
    .any(|marker| joined.contains(marker))
}

fn exit_code_is_vc_redist_missing(exit_code: Option<i32>) -> bool {
    exit_code.is_some_and(|code| code as u32 == 0xC0000135)
}

pub(crate) fn classify_server_exit(exit_code: Option<i32>, log_text: &str) -> LaunchError {
    let lines = server_exit_tail_lines(log_text);
    if exit_code_is_vc_redist_missing(exit_code) || log_line_indicates_vc_redist_failure(&lines) {
        return LaunchError::ServerExited {
            exit_code,
            message: crate::vc_redist::VC_REDIST_REQUIRED_MESSAGE.to_owned(),
            vc_redist_missing: true,
        };
    }
    let detail = lines
        .iter()
        .rev()
        .find(|line| looks_like_error_line(line))
        .or_else(|| lines.last())
        .map(|line| concise_error_line(line));
    let message = match (detail, exit_code) {
        (Some(detail), Some(code)) => {
            format!("SpaceNinjaServer exited unexpectedly (exit code {code}): {detail}")
        }
        (Some(detail), None) => format!("SpaceNinjaServer exited unexpectedly: {detail}"),
        (None, _) => "SpaceNinjaServer exited unexpectedly before becoming ready.".to_owned(),
    };
    LaunchError::ServerExited {
        exit_code,
        message,
        vc_redist_missing: false,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;
    use tempfile::tempdir;

    use super::{
        LaunchError, LaunchOptions, classify_server_exit, launch_local_with_options,
        prepare_client_config, prepare_external_game_launch,
    };
    use crate::layout::LauncherLayout;
    use crate::server_data::{DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT};

    /// The live guard inspects process names system-wide. Serialize the tests
    /// that either create a synthetic Warframe.exe or call the launch guard so
    /// a parallel fixture cannot block an unrelated launch test.
    static LIVE_GUARD_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn process_listed(pid: u32) -> bool {
        let filter = format!("PID eq {pid}");
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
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

    async fn spawn_synthetic_long_lived_process() -> tokio::process::Child {
        let mut command = tokio::process::Command::new("cmd");
        command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        command.spawn().expect("long-lived synthetic process")
    }

    fn powershell_executable() -> std::path::PathBuf {
        let system_root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe")
    }

    fn write_synthetic_instance(
        instance: &Path,
        executable_bytes: Option<&[u8]>,
        catalog_id: &str,
    ) {
        std::fs::create_dir_all(instance).unwrap();
        match executable_bytes {
            Some(bytes) => std::fs::write(instance.join("Warframe.x64.exe"), bytes).unwrap(),
            None => {
                let system_root = std::env::var_os("SystemRoot")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
                std::fs::copy(
                    system_root.join("System32").join("ping.exe"),
                    instance.join("Warframe.x64.exe"),
                )
                .expect("copy ping as synthetic Warframe");
            }
        }
        std::fs::write(instance.join("dwmapi.dll"), b"synthetic bootstrapper").unwrap();
        write_launch_manifest(
            instance,
            catalog_id,
            "28.9.9",
            "Warframe.x64.exe",
            Some("dwmapi.dll"),
        );
    }

    #[test]
    fn preflight_requires_executable_dll_and_writes_isolated_loopback_config() {
        let root = tempdir().expect("tempdir");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&instance).unwrap();
        let missing =
            prepare_client_config(&instance, &profile, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT)
                .expect_err("missing files");
        assert!(matches!(missing, LaunchError::InvalidLayout(_)));
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"placeholder").unwrap();
        let missing_manifest =
            prepare_client_config(&instance, &profile, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT)
                .expect_err("manifest");
        assert!(matches!(missing_manifest, LaunchError::InvalidLayout(_)));
        crate::installed_manifest::write_staged_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "preflight-op",
            "",
            None,
        )
        .unwrap();
        let config =
            prepare_client_config(&instance, &profile, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT)
                .expect("valid config");
        assert!(profile.is_dir());
        assert_eq!(config.http_port, DEFAULT_HTTP_PORT);
        assert_eq!(config.https_port, DEFAULT_HTTPS_PORT);
        assert_eq!(config.server_host, "127.0.0.1");
        let text = std::fs::read_to_string(instance.join("OpenWF/Client Config.json")).unwrap();
        assert!(text.contains("forced_profile_dir"));
        assert!(text.contains(&profile.to_string_lossy().replace('\\', "\\\\")));
        assert!(!text.contains("autologin"));
    }

    #[test]
    fn preflight_rejects_relative_profile() {
        let root = tempdir().expect("tempdir");
        std::fs::write(root.path().join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(root.path().join("dwmapi.dll"), b"placeholder").unwrap();
        crate::installed_manifest::write_staged_manifest(
            root.path(),
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "preflight-op",
            "",
            None,
        )
        .unwrap();
        let result = prepare_client_config(
            root.path(),
            Path::new("relative-profile"),
            DEFAULT_HTTP_PORT,
            DEFAULT_HTTPS_PORT,
        );
        assert!(matches!(result, Err(LaunchError::InvalidLayout(_))));
    }

    #[test]
    fn launch_preflight_uses_the_bootstrapper_recorded_for_an_older_build() {
        let root = tempdir().expect("tempdir");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("wtsapi32.dll"), b"older bootstrapper").unwrap();
        crate::installed_manifest::write_staged_manifest(
            &instance,
            "steam:123456789",
            "28.9.9",
            "wtsapi32.dll",
            "preflight-op",
            "",
            None,
        )
        .unwrap();
        assert!(!instance.join("dwmapi.dll").exists());
        prepare_client_config(&instance, &profile, DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT)
            .expect("wtsapi32.dll satisfies launch preflight for the recorded older build");
    }

    #[test]
    fn client_config_uses_configured_sns_http_and_https_ports() {
        let root = tempdir().expect("tempdir");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"placeholder").unwrap();
        crate::installed_manifest::write_staged_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "preflight-op",
            "",
            None,
        )
        .unwrap();
        let config = prepare_client_config(&instance, &profile, 18081, 18444)
            .expect("custom ports produce a local config");
        assert_eq!(config.http_port, 18081);
        assert_eq!(config.https_port, 18444);
        let text = std::fs::read_to_string(instance.join("OpenWF/Client Config.json")).unwrap();
        assert!(text.contains("18081"));
        assert!(text.contains("18444"));
    }

    #[test]
    fn preflight_preserves_manual_settings_and_does_not_rewrite_an_unchanged_file() {
        let root = tempdir().expect("tempdir");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"placeholder").unwrap();
        crate::installed_manifest::write_staged_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "dwmapi.dll",
            "preflight-op",
            "",
            None,
        )
        .unwrap();
        let config_path = instance.join("OpenWF").join("Client Config.json");
        let manual = serde_json::json!({
            "manual_note": "keep formatting and key",
            "autologin_password": "manual-whirlpool-hash",
            "server_host": "127.0.0.1",
            "http_port": 80,
            "https_port": 443,
            "forced_profile_dir": profile.to_string_lossy(),
        });
        let compact = serde_json::to_vec(&manual).unwrap();
        std::fs::write(&config_path, &compact).unwrap();

        prepare_client_config(&instance, &profile, 80, 443).expect("unchanged launch config");
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            compact,
            "unchanged routing must not rewrite or reformat the file"
        );

        prepare_client_config(&instance, &profile, 18080, 18443).expect("changed routing");
        let merged: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(merged["manual_note"], "keep formatting and key");
        assert_eq!(merged["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(merged["http_port"], 18080);
        assert_eq!(merged["https_port"], 18443);
    }

    #[test]
    fn live_warframe_launch_error_is_clean_name_and_pid_text() {
        let error = LaunchError::LiveWarframeRunning(
            "Warframe.exe (PID 4242), Launcher.exe (PID 77)".to_owned(),
        )
        .to_string();
        assert!(error.contains("account ban"));
        assert!(error.contains("Warframe.exe (PID 4242)"));
        assert!(error.contains("Launcher.exe (PID 77)"));
        assert!(!error.contains("RunningWarframe {"));
        assert!(!error.contains("pid:"));
    }

    #[test]
    fn server_exit_message_is_readable_and_uses_the_last_error_line() {
        let error = classify_server_exit(
            Some(1),
            "starting SpaceNinjaServer\n\
             Error: failed to start mongod-x64-win32-7.0.34.exe\n\
                 at ChildProcess._handle.onexit (node:internal/child_process:504:5)\n\
             Node.js v26.15.1\n",
        );
        let message = error.to_string();
        assert_eq!(
            message,
            "SpaceNinjaServer exited unexpectedly (exit code 1): Error: failed to start mongod-x64-win32-7.0.34.exe"
        );
        assert!(!message.contains("Some("));
        assert!(!message.contains("ServerExited"));
        assert!(!message.contains("Node.js v26.15.1"));
    }

    #[test]
    fn server_exit_message_falls_back_when_stderr_is_empty() {
        let error = classify_server_exit(Some(1), " \r\n\t\n");
        assert_eq!(
            error.to_string(),
            "SpaceNinjaServer exited unexpectedly before becoming ready."
        );
        assert!(!error.to_string().contains("Some("));
    }

    #[test]
    fn server_exit_classifies_vc_runtime_failures_from_stderr() {
        for log in [
            "Error: spawn mongod-x64-win32-7.0.34.exe failed with 3221225781",
            "mongod exit code 0xC0000135 (STATUS_DLL_NOT_FOUND)",
            "vc_redist.x64.exe is required before starting mongod",
        ] {
            let error = classify_server_exit(Some(1), log);
            assert!(
                matches!(
                    error,
                    LaunchError::ServerExited {
                        vc_redist_missing: true,
                        ..
                    }
                ),
                "must classify VC++ failure for {log:?}"
            );
            assert_eq!(
                error.to_string(),
                crate::vc_redist::VC_REDIST_REQUIRED_MESSAGE
            );
            assert!(!error.to_string().contains("Some("));
        }
    }

    #[test]
    fn chat_dependent_historical_build_warns_before_launch_but_other_rows_do_not() {
        let root = tempdir().unwrap();
        let manifest = crate::installed_manifest::InstalledManifest {
            schema_version: 1,
            catalog_id: "steam:232461576962714068".to_owned(),
            target_version: "16.5.5".to_owned(),
            sideload_required: false,
            bootstrapper_dll: Some("wtsapi32.dll".to_owned()),
            executable_name: "Warframe.x64.exe".to_owned(),
            supported_languages: Vec::new(),
            supported_graphics_drivers: Vec::new(),
            install_kind: "catalogInstall".to_owned(),
            operation_id: "chat-warning-test".to_owned(),
            archive_sha256: String::new(),
            applied_legacy_fixes: Vec::new(),
            applied_optional_patches: Vec::new(),
            files: Vec::new(),
        };
        let warning = super::chat_server_warning(root.path(), &manifest)
            .expect("16.5.5 warns when optional Chat is absent");
        assert!(warning.contains("Warframe 16.5.5"));
        assert!(warning.contains("optional Chat server"));
        assert!(warning.contains("random crashes"));
        assert!(warning.contains("not installed or enabled"));

        let mut modern = manifest.clone();
        modern.catalog_id = "steam:174676543101364914".to_owned();
        modern.target_version = "24.2.0".to_owned();
        assert_eq!(super::chat_server_warning(root.path(), &modern), None);
        let mut other = manifest;
        other.catalog_id = "steam:7091405412400346572".to_owned();
        other.target_version = "14.0.0".to_owned();
        assert_eq!(super::chat_server_warning(root.path(), &other), None);
    }

    fn write_launch_manifest(
        instance: &Path,
        catalog_id: &str,
        target_version: &str,
        executable_name: &str,
        bootstrapper_dll: Option<&str>,
    ) {
        let metadata = crate::installed_manifest::ManifestWriteMetadata {
            executable_name,
            supported_languages: &[],
            supported_graphics_drivers: &[],
            install_kind: crate::installed_manifest::INSTALL_KIND_CATALOG,
            sideload_required: None,
        };
        crate::installed_manifest::write_staged_manifest_with_metadata(
            instance,
            catalog_id,
            target_version,
            bootstrapper_dll,
            "external-launch-test",
            "",
            &[],
            &metadata,
            None,
        )
        .unwrap();
    }

    #[test]
    fn external_launch_preserves_remote_client_config_and_does_not_touch_server_data() {
        let root = tempdir().expect("tempdir");
        let instance = root.path().join("Games/build");
        let profile = root.path().join("profiles/external");
        let openwf = instance.join("OpenWF");
        std::fs::create_dir_all(&openwf).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(instance.join("dwmapi.dll"), b"placeholder").unwrap();
        let original_config = r#"{
  "server_host": "play.example.test",
  "http_port": 18080,
  "https_port": 18443,
  "autologin_password": "manual-whirlpool-hash",
  "auto_start_scripts": ["Manual.lua"],
  "manual_note": "keep me",
  "forced_profile_dir": "E:\\Old\\profile"
}"#;
        let config_path = openwf.join("Client Config.json");
        std::fs::write(&config_path, original_config).unwrap();
        let server_config = root.path().join("OpenWF-Core/ServerData/config.json");
        std::fs::create_dir_all(server_config.parent().unwrap()).unwrap();
        std::fs::write(&server_config, b"server-data-sentinel").unwrap();
        write_launch_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "Warframe.x64.exe",
            Some("dwmapi.dll"),
        );

        let prepared = prepare_external_game_launch(&instance, &profile).unwrap();
        assert_eq!(prepared.server_host, "play.example.test");
        assert_eq!(prepared.http_port, 18080);
        assert!(prepared.arguments.is_empty());
        assert_eq!(prepared.executable_name, "Warframe.x64.exe");
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        assert_eq!(parsed["server_host"], "play.example.test");
        assert_eq!(parsed["http_port"], 18080);
        assert_eq!(parsed["https_port"], 18443);
        assert_eq!(parsed["autologin_password"], "manual-whirlpool-hash");
        assert_eq!(
            parsed["auto_start_scripts"],
            serde_json::json!(["Manual.lua"])
        );
        assert_eq!(parsed["manual_note"], "keep me");
        assert_eq!(
            parsed["forced_profile_dir"],
            profile.to_string_lossy().as_ref()
        );
        assert_eq!(
            std::fs::read(&server_config).unwrap(),
            b"server-data-sentinel",
            "client-only configuration must not read or rewrite ServerData"
        );
        assert!(!root.path().join("ServerData").exists());
        let first_bytes = std::fs::read(&config_path).unwrap();
        prepare_external_game_launch(&instance, &profile).unwrap();
        assert_eq!(
            std::fs::read(&config_path).unwrap(),
            first_bytes,
            "an already routed Client Config.json must not be rewritten"
        );
    }

    #[test]
    fn external_launch_renders_remote_host_and_port_for_legacy_and_special_runtimes() {
        let root = tempdir().expect("tempdir");
        let profile = root.path().join("profiles/external");

        let legacy = root.path().join("Games/legacy");
        std::fs::create_dir_all(legacy.join("OpenWF")).unwrap();
        std::fs::write(legacy.join("Warframe.x64.exe"), b"placeholder").unwrap();
        std::fs::write(
            legacy.join("OpenWF/Client Config.json"),
            br#"{"server_host":"play.example.test","http_port":18080,"https_port":18443}"#,
        )
        .unwrap();
        write_launch_manifest(
            &legacy,
            "steam:9176710083987114410",
            "7.3.0",
            "Warframe.x64.exe",
            None,
        );
        let prepared = prepare_external_game_launch(&legacy, &profile).unwrap();
        assert_eq!(
            prepared.arguments,
            vec!["-webserver:http://play.example.test:18080/api/".to_owned()]
        );

        let special = root.path().join("Games/special");
        std::fs::create_dir_all(special.join("OpenWF")).unwrap();
        std::fs::write(special.join("Warframe.exe"), b"placeholder").unwrap();
        std::fs::write(
            special.join("OpenWF/Client Config.json"),
            br#"{"server_host":"192.0.2.25","http_port":18082,"https_port":18443,"fallback_language":"fr","fallback_windowMode":1}"#,
        )
        .unwrap();
        write_launch_manifest(&special, "user:5.1.0", "5.1.0", "Warframe.exe", None);
        let prepared = prepare_external_game_launch(&special, &profile).unwrap();
        assert_eq!(
            prepared.arguments,
            vec![
                "-webserver:http://192.0.2.25:18082/api/".to_owned(),
                "-language:fr".to_owned(),
                "-fullscreen:1".to_owned(),
            ]
        );

        let old_special = root.path().join("Games/old-special");
        std::fs::create_dir_all(old_special.join("OpenWF")).unwrap();
        std::fs::write(old_special.join("Warframe.exe"), b"placeholder").unwrap();
        std::fs::write(old_special.join("version.dll"), b"placeholder").unwrap();
        std::fs::write(old_special.join("32-bitstrapper.asi"), b"placeholder").unwrap();
        std::fs::write(
            old_special.join("OpenWF/Client Config.json"),
            br#"{"server_host":"192.0.2.26","http_port":18083,"https_port":18443}"#,
        )
        .unwrap();
        write_launch_manifest(
            &old_special,
            "user:13.1.1",
            "13.1.1",
            "Warframe.exe",
            Some("version.dll"),
        );
        let prepared = prepare_external_game_launch(&old_special, &profile).unwrap();
        assert_eq!(
            prepared.arguments,
            vec![
                "-owfServerHost:192.0.2.26".to_owned(),
                "-owfHttpPort:18083".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn client_only_launch_still_blocks_when_live_retail_warframe_is_running() {
        let _live_guard = LIVE_GUARD_TEST_LOCK.lock().await;
        let root = tempdir().expect("tempdir");
        let fake_retail = root.path().join("retail").join("Warframe.exe");
        std::fs::create_dir_all(fake_retail.parent().unwrap()).unwrap();
        let system_ping = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()),
        )
        .join("System32")
        .join("ping.exe");
        std::fs::copy(&system_ping, &fake_retail).expect("copy ping as synthetic retail Warframe");
        let mut retail = std::process::Command::new(&fake_retail)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn synthetic retail Warframe");
        std::thread::sleep(std::time::Duration::from_millis(150));

        let launcher_root = root.path().join("launcher");
        let layout = LauncherLayout::new(&launcher_root);
        let instance = layout.games_dir().join("not-reached");
        let result = launch_local_with_options(
            &instance,
            &root.path().join("profile"),
            &layout.node_exe(),
            &layout.server_dir(),
            &layout.runtime_logs_dir(),
            std::time::Duration::from_secs(1),
            LaunchOptions {
                start_local_server: false,
                ..LaunchOptions::default()
            },
        )
        .await;
        let _ = retail.kill();
        let _ = retail.wait();
        let error = result.expect_err("live retail Warframe must block client-only launch");
        assert!(
            matches!(error, LaunchError::LiveWarframeRunning(_)),
            "unexpected launch error: {error}"
        );
    }

    #[tokio::test]
    async fn server_only_managed_launch_tracks_only_the_server_child() {
        let mut command = tokio::process::Command::new("cmd");
        command
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = command.spawn().expect("spawn synthetic server");
        let server_pid = server.id().expect("server pid");
        let mut launch = super::test_server_only_launch(server);

        assert!(launch.server_only());
        assert!(launch.server_managed());
        assert_eq!(launch.game_pid(), None);
        assert_eq!(launch.server_pid(), Some(server_pid));
        assert_eq!(launch.http_port(), Some(18080));
        assert_eq!(launch.https_port(), Some(18444));
        assert_eq!(launch.http_endpoint(), Some("http://127.0.0.1:18080"));
        assert_eq!(launch.https_endpoint(), Some("https://127.0.0.1:18444"));
        assert!(launch.is_running());
        assert!(!launch.game_exited());
        assert_eq!(launch.game_exit_code(), None);
        launch.stop().await;
    }

    #[tokio::test]
    async fn server_only_managed_launch_reports_not_running_after_server_exit() {
        let mut command = tokio::process::Command::new("cmd");
        command
            .args(["/C", "exit", "0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let server = command.spawn().expect("spawn short-lived synthetic server");
        let mut launch = super::test_server_only_launch(server);
        let mut stopped = false;
        for _ in 0..100 {
            if !launch.is_running() {
                stopped = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(stopped, "server-only launch must report the exited server");
        assert!(!launch.game_exited());
        launch.stop().await;
    }

    #[tokio::test]
    async fn attach_game_uses_running_server_and_keeps_it_alive_after_game_exit() {
        let _live_guard = LIVE_GUARD_TEST_LOCK.lock().await;
        let root = tempdir().expect("tempdir");
        let launcher_root = root.path().join("launcher");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        write_synthetic_instance(&instance, None, "steam:123456789");
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let mut launch = super::test_server_only_launch(server);

        super::attach_game_to_existing_server(
            &mut launch,
            &launcher_root,
            &instance,
            &profile,
            true,
        )
        .await
        .expect("game attaches to the running standalone server");

        assert_eq!(launch.server_pid(), Some(server_pid));
        assert!(process_listed(server_pid));
        assert!(!launch.server_only());
        assert!(launch.keep_server_after_game_exit());
        let game_pid = launch.game_pid().expect("game pid");
        assert_ne!(game_pid, server_pid);
        let parsed: serde_json::Value = serde_json::from_slice(
            &std::fs::read(instance.join("OpenWF/Client Config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["server_host"], "127.0.0.1");
        assert_eq!(parsed["http_port"], 18080);
        assert_eq!(parsed["https_port"], 18444);
        assert_eq!(
            parsed["forced_profile_dir"],
            profile.to_string_lossy().as_ref()
        );

        let mut exited = false;
        for _ in 0..100 {
            if launch.game_exited() {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(exited, "synthetic game without arguments must exit");
        assert!(
            process_listed(server_pid),
            "the existing server must survive the attached game exiting"
        );
        assert_eq!(launch.server_pid(), Some(server_pid));

        launch.stop().await;
        wait_until_process_exits(server_pid).await;
    }

    #[tokio::test]
    async fn failed_attach_keeps_the_running_standalone_server_untouched() {
        let _live_guard = LIVE_GUARD_TEST_LOCK.lock().await;
        let root = tempdir().expect("tempdir");
        let launcher_root = root.path().join("launcher");
        let instance = root.path().join("instance");
        let profile = root.path().join("profile");
        write_synthetic_instance(&instance, Some(b"not a PE executable"), "steam:123456789");
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let mut launch = super::test_server_only_launch(server);

        let error = super::attach_game_to_existing_server(
            &mut launch,
            &launcher_root,
            &instance,
            &profile,
            true,
        )
        .await
        .expect_err("invalid synthetic executable must fail to start");
        assert!(matches!(error, LaunchError::GameStart(_)), "{error}");
        assert!(launch.server_only());
        assert_eq!(launch.game_pid(), None);
        assert_eq!(launch.server_pid(), Some(server_pid));
        assert!(!launch.keep_server_after_game_exit());
        assert!(
            process_listed(server_pid),
            "a failed game spawn must leave the standalone server running"
        );

        launch.stop().await;
        wait_until_process_exits(server_pid).await;
    }

    #[tokio::test]
    async fn stop_game_keep_server_spawns_missing_viewer_and_stops_only_the_game() {
        let root = tempdir().expect("tempdir");
        let log_path = root.path().join("server.log");
        std::fs::write(&log_path, b"").unwrap();
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("long-lived synthetic game");
        let game_pid = game.id();
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let mut launch =
            super::test_attached_game_launch(game, server, None, Some(log_path.clone()));
        let mut captured_paths = None;

        launch
            .stop_game_and_keep_server_with(|_log_directory, requested_log, job| {
                captured_paths = Some(requested_log.to_path_buf());
                let mut command = tokio::process::Command::new("cmd");
                command
                    .args(["/C", "ping", "-n", "30", "127.0.0.1"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(crate::CREATE_NO_WINDOW);
                let viewer = command.spawn().map_err(|error| {
                    LaunchError::Prepare(format!("spawn synthetic viewer: {error}"))
                })?;
                let handle = viewer.raw_handle().ok_or_else(|| {
                    LaunchError::Prepare("synthetic viewer has no process handle".to_owned())
                })?;
                job.assign(handle).map_err(|error| {
                    LaunchError::Prepare(format!("assign synthetic viewer: {error}"))
                })?;
                Ok(viewer)
            })
            .await
            .expect("stop game while keeping the server");

        assert_eq!(captured_paths.as_deref(), Some(log_path.as_path()));
        let viewer_pid = launch
            .console_viewer_pid()
            .expect("missing console viewer must be restarted");
        assert_eq!(launch.game_pid(), None);
        assert!(launch.server_only());
        assert!(launch.keep_server_after_game_exit());
        assert_eq!(launch.server_pid(), Some(server_pid));
        assert!(process_listed(server_pid));
        assert!(process_listed(viewer_pid));
        wait_until_process_exits(game_pid).await;

        launch.stop().await;
        wait_until_process_exits(server_pid).await;
        wait_until_process_exits(viewer_pid).await;
    }

    #[test]
    fn graceful_server_shutdown_timeout_is_five_seconds() {
        assert_eq!(
            super::GRACEFUL_SERVER_SHUTDOWN_TIMEOUT,
            Duration::from_secs(5)
        );
    }

    #[test]
    fn console_viewer_header_clarifies_closing_does_not_stop_the_server() {
        assert!(
            super::CONSOLE_VIEWER_SCRIPT
                .contains("SpaceNinjaServer Live Log (closing does not stop server)")
        );
        assert!(super::CONSOLE_VIEWER_SCRIPT.contains(
            "closing this window does not stop the server; use Stop server in OpenWF-Launcher"
        ));
    }

    #[tokio::test]
    async fn graceful_shutdown_signal_runs_on_blocking_worker() {
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let launch = super::test_server_only_launch(server);
        let caller_thread = std::thread::current().id();
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            launch.stop_with_server_shutdown(Duration::from_millis(50), move |signaled| {
                assert_eq!(signaled, server_pid);
                assert_ne!(
                    std::thread::current().id(),
                    caller_thread,
                    "request_ctrl_c must not block the async worker thread"
                );
                Ok(crate::hidden_console::CtrlCStatus::Sent)
            }),
        )
        .await
        .expect("shutdown must be bounded");
        assert_eq!(outcome, super::ServerShutdownOutcome::Forced);
        wait_until_process_exits(server_pid).await;
    }

    #[tokio::test]
    async fn stop_game_keep_server_logs_viewer_restart_failure_without_returning_error() {
        let root = tempdir().expect("tempdir");
        let log_path = root.path().join("server.log");
        std::fs::write(&log_path, b"").unwrap();
        let game = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("long-lived synthetic game");
        let game_pid = game.id();
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let mut launch =
            super::test_attached_game_launch(game, server, None, Some(log_path.clone()));
        launch
            .stop_game_and_keep_server_with(|_log_directory, _requested_log, _job| {
                Err(super::LaunchError::Prepare(
                    "simulated console viewer restart failure".to_owned(),
                ))
            })
            .await
            .expect("viewer restart failure after stopping the game must be non-fatal");
        assert_eq!(launch.game_pid(), None);
        assert!(launch.server_only());
        assert_eq!(launch.server_pid(), Some(server_pid));
        assert_eq!(launch.console_viewer_pid(), None);
        assert!(process_listed(server_pid));
        wait_until_process_exits(game_pid).await;
        launch.stop().await;
        wait_until_process_exits(server_pid).await;
    }

    #[tokio::test]
    async fn hidden_console_process_is_invisible_and_feeds_combined_server_log() {
        let root = tempdir().expect("tempdir");
        let probe_script = root.path().join("console-probe.ps1");
        std::fs::write(
            &probe_script,
            r#"Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class OpenWfHiddenConsoleProbe {
    [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
}
'@
$handle = [OpenWfHiddenConsoleProbe]::GetConsoleWindow()
[Console]::Out.WriteLine('console_present=' + ($handle -ne [IntPtr]::Zero))
[Console]::Out.WriteLine('console_visible=' + [OpenWfHiddenConsoleProbe]::IsWindowVisible($handle))
[Console]::Out.Flush()
[Console]::Error.WriteLine('stderr_probe=ok')
[Console]::Error.Flush()
"#,
        )
        .unwrap();
        let powershell = powershell_executable();
        let script_argument = probe_script.to_string_lossy().into_owned();
        let mut process = super::ServerProcess::spawn_hidden_console(
            &powershell,
            [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                script_argument.as_str(),
            ],
            root.path(),
        )
        .expect("spawn hidden-console probe");
        let stdout = process.take_stdout().expect("stdout pipe");
        let stderr = process.take_stderr().expect("stderr pipe");

        let combined_path = root.path().join("server.log");
        let stdout_path = root.path().join("sns-service.stdout.log");
        let stderr_path = root.path().join("sns-service.stderr.log");
        let combined = std::sync::Arc::new(std::sync::Mutex::new(
            crate::log_rotation::RotatingLog::open(&combined_path).unwrap(),
        ));
        let stdout_log = std::sync::Arc::new(std::sync::Mutex::new(
            crate::log_rotation::RotatingLog::open(&stdout_path).unwrap(),
        ));
        let stderr_log = std::sync::Arc::new(std::sync::Mutex::new(
            crate::log_rotation::RotatingLog::open(&stderr_path).unwrap(),
        ));
        let stdout_pump = tokio::spawn(crate::log_rotation::pump_reader_to_logs(
            stdout,
            vec![combined.clone(), stdout_log],
        ));
        let stderr_pump = tokio::spawn(crate::log_rotation::pump_reader_to_logs(
            stderr,
            vec![combined, stderr_log],
        ));

        let exit = tokio::time::timeout(Duration::from_secs(10), process.wait())
            .await
            .expect("hidden-console probe must finish")
            .expect("wait for hidden-console probe");
        assert_eq!(exit.code(), Some(0));
        let stdout_result = tokio::time::timeout(Duration::from_secs(2), stdout_pump)
            .await
            .expect("stdout pump must finish")
            .expect("stdout pump task");
        stdout_result.expect("stdout pump result");
        let stderr_result = tokio::time::timeout(Duration::from_secs(2), stderr_pump)
            .await
            .expect("stderr pump must finish")
            .expect("stderr pump task");
        stderr_result.expect("stderr pump result");

        let combined_text = std::fs::read_to_string(&combined_path).unwrap();
        assert!(
            combined_text.contains("console_present=True"),
            "{combined_text}"
        );
        assert!(
            combined_text.contains("console_visible=False"),
            "hidden console must not be visible: {combined_text}"
        );
        assert!(combined_text.contains("stderr_probe=ok"), "{combined_text}");
        let stdout_text = std::fs::read_to_string(&stdout_path).unwrap();
        let stderr_text = std::fs::read_to_string(&stderr_path).unwrap();
        assert!(stdout_text.contains("console_visible=False"));
        assert!(!stdout_text.contains("stderr_probe"));
        assert!(stderr_text.contains("stderr_probe=ok"));
        assert!(!stderr_text.contains("console_visible"));
    }

    #[tokio::test]
    async fn graceful_server_shutdown_succeeds_when_child_exits_on_signal() {
        let root = tempdir().expect("tempdir");
        let marker = root.path().join("exit.signal");
        let wait_script = root.path().join("wait-for-exit.ps1");
        std::fs::write(
            &wait_script,
            r#"$deadline = (Get-Date).AddSeconds(15)
while (-not (Test-Path -LiteralPath $env:OPENWF_TEST_EXIT_MARKER)) {
    if ((Get-Date) -ge $deadline) { exit 9 }
    Start-Sleep -Milliseconds 20
}
exit 0
"#,
        )
        .unwrap();
        let mut command = tokio::process::Command::new(powershell_executable());
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&wait_script)
            .env("OPENWF_TEST_EXIT_MARKER", &marker)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW);
        let child = command
            .spawn()
            .expect("spawn child that exits when signalled");
        let child_pid = child.id().expect("child pid");
        let launch = super::test_server_only_launch(child);
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(8),
            launch.stop_with_server_shutdown(Duration::from_secs(5), move |pid| {
                assert_eq!(pid, child_pid);
                std::fs::write(&marker, b"exit").expect("write exit signal marker");
                Ok(crate::hidden_console::CtrlCStatus::Sent)
            }),
        )
        .await
        .expect("graceful stop must be bounded");
        assert_eq!(outcome, super::ServerShutdownOutcome::Graceful);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "child must exit within the graceful shutdown budget"
        );
        wait_until_process_exits(child_pid).await;
    }

    #[tokio::test]
    async fn graceful_server_shutdown_timeout_falls_back_to_job_termination_without_hanging() {
        let server = spawn_synthetic_long_lived_process().await;
        let server_pid = server.id().expect("server pid");
        let launch = super::test_server_only_launch(server);
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            launch.stop_with_server_shutdown(Duration::from_millis(150), |_pid| {
                Ok(crate::hidden_console::CtrlCStatus::Sent)
            }),
        )
        .await
        .expect("forced fallback must finish without hanging");
        assert_eq!(outcome, super::ServerShutdownOutcome::Forced);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout fallback must drop the job and return promptly"
        );
        wait_until_process_exits(server_pid).await;
    }

    #[cfg(windows)]
    fn make_junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .expect("run mklink");
        assert!(status.success(), "create junction fixture");
    }

    #[cfg(windows)]
    #[test]
    fn external_launch_rejects_junctioned_instance_openwf_and_config_paths() {
        let root = tempdir().expect("tempdir");
        let profile = root.path().join("profiles/external");

        let outside_instance = root.path().join("outside-instance");
        std::fs::create_dir_all(&outside_instance).unwrap();
        std::fs::write(outside_instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        write_launch_manifest(
            &outside_instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "Warframe.x64.exe",
            None,
        );
        let linked_instance = root.path().join("Games").join("linked-instance");
        std::fs::create_dir_all(linked_instance.parent().unwrap()).unwrap();
        make_junction(&linked_instance, &outside_instance);
        let error = prepare_external_game_launch(&linked_instance, &profile).unwrap_err();
        assert!(matches!(error, LaunchError::InvalidLayout(_)), "{error}");
        assert!(!outside_instance.join("OpenWF").exists());
        std::fs::remove_dir(&linked_instance).unwrap();

        let instance = root.path().join("Games").join("linked-openwf");
        std::fs::create_dir_all(&instance).unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"placeholder").unwrap();
        write_launch_manifest(
            &instance,
            "patch:44.1.4.1",
            "44.1.4.1",
            "Warframe.x64.exe",
            None,
        );
        let outside_openwf = root.path().join("outside-openwf");
        std::fs::create_dir_all(&outside_openwf).unwrap();
        let remote_config =
            br#"{"server_host":"remote.example.test","http_port":18080,"https_port":18443}"#;
        std::fs::write(outside_openwf.join("Client Config.json"), remote_config).unwrap();
        let openwf_junction = instance.join("OpenWF");
        make_junction(&openwf_junction, &outside_openwf);
        let error = prepare_external_game_launch(&instance, &profile).unwrap_err();
        assert!(matches!(error, LaunchError::InvalidLayout(_)), "{error}");
        assert_eq!(
            std::fs::read(outside_openwf.join("Client Config.json")).unwrap(),
            remote_config
        );
        std::fs::remove_dir(&openwf_junction).unwrap();

        let config_target = root.path().join("outside-config-link");
        std::fs::create_dir_all(&config_target).unwrap();
        std::fs::write(config_target.join("keep.txt"), b"keep").unwrap();
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        let config_junction = instance.join("OpenWF").join("Client Config.json");
        make_junction(&config_junction, &config_target);
        let error = prepare_external_game_launch(&instance, &profile).unwrap_err();
        assert!(matches!(error, LaunchError::InvalidLayout(_)), "{error}");
        assert_eq!(
            std::fs::read(config_target.join("keep.txt")).unwrap(),
            b"keep"
        );
        assert!(!config_target.join("Client Config.json").exists());
        std::fs::remove_dir(&config_junction).unwrap();
    }
}
