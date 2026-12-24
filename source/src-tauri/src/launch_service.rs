//! Launcher-owned local session launch against a staged/runtime layout.
//!
//! This module deliberately exposes no arbitrary command execution to the web
//! view. Runtime/instance paths come from controlled application state; these
//! functions are the Rust boundary that a later Tauri command will wrap.

use std::fs;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child as GameChild, Command as GameCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openwf_core::runtime::{
    ClientConfigError, LocalEndpoints, merge_local_client_config, read_client_quick_settings,
};
use thiserror::Error;
use tokio::process::{Child as ServerChild, Command as ServerCommand};
use tokio::time::Instant;

use crate::layout::LauncherLayout;
use crate::live_guard::{describe_running_warframes, running_external_warframe_processes};
use crate::log_rotation::{RotatingLog, pump_reader_to_log, wait_for_pump};
use crate::process_job::ProcessJob;
use crate::server_data::SERVER_CONFIG_ARGUMENT;

#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CONSOLE_VIEWER_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][string]$LogPath)
$Host.UI.RawUI.WindowTitle = 'SpaceNinjaServer - OpenWF'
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
    $writer.WriteLine('SpaceNinjaServer stdout/stderr (live log)')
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

#[derive(Debug, Clone, Copy, Default)]
pub struct LaunchOptions {
    /// Show SpaceNinjaServer in its own console window. When false (default),
    /// stdout/stderr are appended to the runtime service logs instead.
    pub show_server_console: bool,
    /// Set only after the user was explicitly warned that this historical
    /// build requires the optional local Chat server.
    pub allow_missing_chat_server: bool,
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

/// A launched game and its private local server. The caller owns both children.
#[derive(Debug)]
pub struct ManagedLaunch {
    game: GameChild,
    server: ServerChild,
    /// PowerShell Get-Content viewer for the server log in visible-console mode.
    console_viewer: Option<ServerChild>,
    pub profile_directory: PathBuf,
    /// Persistent SpaceNinjaServer database/config root, outside game versions.
    pub server_data_directory: PathBuf,
    /// Effective loopback HTTP port configured for this launch.
    pub http_port: u16,
    /// Effective loopback HTTPS port configured for this launch.
    pub https_port: u16,
    pub http_endpoint: String,
    pub https_endpoint: String,
    log_pumps: Vec<tokio::task::JoinHandle<std::io::Result<()>>>,
    fallback_guard: Option<ServerFallbackGuard>,
    started_at: std::time::Instant,
    /// `None` while running, `Some(None)` when Windows reports no code.
    game_exit_code: Option<Option<i32>>,
    /// Closing the last handle kills all remaining processes in this session,
    /// including when the launcher process itself exits unexpectedly.
    _job: ProcessJob,
}

impl ManagedLaunch {
    pub fn game_pid(&self) -> u32 {
        self.game.id()
    }

    pub fn server_pid(&self) -> Option<u32> {
        self.server.id()
    }

    fn observe_game_exit(&mut self) {
        if self.game_exit_code.is_none()
            && let Ok(Some(status)) = self.game.try_wait()
        {
            self.game_exit_code = Some(status.code());
        }
    }

    /// True while both processes are still present. Does not modify them.
    pub fn is_running(&mut self) -> bool {
        self.observe_game_exit();
        let game_running = self.game_exit_code.is_none();
        let server_running = matches!(self.server.try_wait(), Ok(None));
        game_running && server_running
    }

    /// True once the game child we own has exited, even if its server tree is
    /// still alive. This is the trigger for automatic session cleanup.
    pub fn game_exited(&mut self) -> bool {
        self.observe_game_exit();
        self.game_exit_code.is_some()
    }

    pub fn game_exit_code(&mut self) -> Option<Option<i32>> {
        self.observe_game_exit();
        self.game_exit_code
    }

    pub fn game_uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Best-effort cancellation for a failed test/temporary session. The game
    /// here is the exact child spawned by this call, never a discovered process.
    /// Production shutdown should additionally own server trees in a Job Object.
    pub async fn stop(self) {
        let ManagedLaunch {
            mut game,
            mut server,
            mut console_viewer,
            log_pumps: pumps,
            fallback_guard,
            _job: job,
            ..
        } = self;
        // Terminate every process in the job before waiting for pipe EOF.
        // Descendants inherit the log pipes, so a live job would otherwise
        // keep the pumps open and stall shutdown.
        drop(job);
        let _ = game.try_wait();
        let _ = game.kill();
        let _ = tokio::task::spawn_blocking(move || game.wait()).await;
        let _ = server.kill().await;
        let _ = server.wait().await;
        if let Some(mut viewer) = console_viewer.take() {
            let _ = viewer.kill().await;
            let _ = viewer.wait().await;
        }
        for task in pumps {
            wait_for_pump(task).await;
        }
        drop(fallback_guard);
    }
}

#[cfg(test)]
pub(crate) fn test_managed_launch(
    game: GameChild,
    server: ServerChild,
    viewer: Option<ServerChild>,
) -> ManagedLaunch {
    let job = ProcessJob::kill_on_close().expect("test process job");
    job.assign(game.as_raw_handle())
        .expect("assign test game process");
    job.assign(server.raw_handle().expect("test server handle"))
        .expect("assign test server process");
    if let Some(viewer) = &viewer {
        job.assign(viewer.raw_handle().expect("test viewer handle"))
            .expect("assign test viewer process");
    }
    ManagedLaunch {
        game,
        server,
        console_viewer: viewer,
        profile_directory: PathBuf::from("test-profile"),
        server_data_directory: PathBuf::from("test-ServerData"),
        http_port: 18080,
        https_port: 18444,
        http_endpoint: "http://127.0.0.1:18080".to_owned(),
        https_endpoint: "https://127.0.0.1:18444".to_owned(),
        log_pumps: Vec::new(),
        fallback_guard: None,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        _job: job,
    }
}

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("runtime layout is incomplete: {0}")]
    InvalidLayout(String),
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

/// Validate paths and merge only the launcher-owned Bootstrapper routing
/// settings. Existing manual preferences and the stored autologin hash are
/// preserved; an unchanged file is not written or reformatted.
pub struct LaunchGameConfiguration {
    pub endpoints: LocalEndpoints,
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
    if let Some(runtime) = special_runtime {
        for file in &runtime.files {
            require_file(&instance_directory.join(&file.name), &runtime.label)?;
        }
    }
    if !profile_directory.is_absolute() {
        return Err(LaunchError::InvalidLayout(
            "profile directory must be absolute".to_owned(),
        ));
    }
    let endpoints = LocalEndpoints::loopback(http_port, https_port)?;
    fs::create_dir_all(profile_directory)
        .map_err(|error| LaunchError::Prepare(format!("create profile directory: {error}")))?;
    let openwf = instance_directory.join("OpenWF");
    fs::create_dir_all(&openwf)
        .map_err(|error| LaunchError::Prepare(format!("create OpenWF directory: {error}")))?;
    let config_path = openwf.join("Client Config.json");
    let existing = match fs::read(&config_path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(LaunchError::Prepare(format!(
                "read existing client config: {error}"
            )));
        }
    };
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
                argument
                    .replace("{httpPort}", &endpoints.http_port.to_string())
                    .replace("{language}", &language)
                    .replace("{fullscreen}", fullscreen)
            }));
        }
    }
    Ok(LaunchGameConfiguration {
        endpoints,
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
    crate::server_data::recover_server_fallback_label(launcher_root)
        .map_err(|error| LaunchError::Prepare(error.to_string()))?;
    let running = running_external_warframe_processes(launcher_root)
        .map_err(|error| LaunchError::LiveGuard(error.to_string()))?;
    if !running.is_empty() {
        return Err(LaunchError::LiveWarframeRunning(
            describe_running_warframes(&running),
        ));
    }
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
    let config = &launch_configuration.endpoints;
    if !options.allow_missing_chat_server {
        let manifest =
            crate::installed_manifest::load_manifest(instance_directory).map_err(|error| {
                LaunchError::InvalidLayout(format!("installed integrity record: {error}"))
            })?;
        if let Some(warning) = chat_server_warning(launcher_root, &manifest) {
            return Err(LaunchError::ChatServerRequired(warning));
        }
    }
    let job = ProcessJob::kill_on_close()
        .map_err(|error| LaunchError::Prepare(format!("create process ownership job: {error}")))?;

    let console_log_path = log_directory.join("sns-service.console.log");
    let stderr_log_path = log_directory.join("sns-service.stderr.log");
    let mut server_command = ServerCommand::new(node_executable);
    let (stdout_log, stderr_log) = if options.show_server_console {
        // Node writes to a fresh log for this launch. A console-subsystem
        // PowerShell viewer tails that log in a new console, so output is both
        // visible and retained. Redirecting Node to the new console directly
        // inherited unusable standard handles from the GUI process (blank window).
        let output = RotatingLog::open_fresh(&console_log_path).map_err(|error| {
            LaunchError::Prepare(format!("open {}: {error}", console_log_path.display()))
        })?;
        let shared = Arc::new(Mutex::new(output));
        (shared.clone(), shared)
    } else {
        (
            Arc::new(Mutex::new(
                RotatingLog::open(&log_directory.join("sns-service.stdout.log")).map_err(
                    |error| LaunchError::Prepare(format!("open server stdout log: {error}")),
                )?,
            )),
            Arc::new(Mutex::new(RotatingLog::open(&stderr_log_path).map_err(
                |error| LaunchError::Prepare(format!("open server stderr log: {error}")),
            )?)),
        )
    };
    server_command
        .args([
            "--experimental-strip-types",
            "src/index.ts",
            "--configPath",
            SERVER_CONFIG_ARGUMENT,
        ])
        .current_dir(server_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Pipes are always redirected; even visible-console mode uses a separate
    // PowerShell viewer that tails the log file. Node itself must therefore
    // never allocate its own console window.
    server_command.creation_flags(crate::CREATE_NO_WINDOW);
    let mut server = server_command
        .spawn()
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
    if let Some(stdout) = server.stdout.take() {
        log_pumps.push(tokio::spawn(pump_reader_to_log(stdout, stdout_log)));
    }
    if let Some(stderr) = server.stderr.take() {
        log_pumps.push(tokio::spawn(pump_reader_to_log(stderr, stderr_log)));
    }
    let console_viewer = if options.show_server_console {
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
    let http_endpoint = format!("http://127.0.0.1:{}", config.http_port);
    let exit_log_path = if options.show_server_console {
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

    let game_executable = instance_directory.join(&launch_configuration.executable_name);
    let mut game_command = GameCommand::new(&game_executable);
    game_command
        .args(&launch_configuration.arguments)
        .current_dir(instance_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let game = match game_command.spawn() {
        Ok(game) => game,
        Err(error) => {
            let _ = server.kill().await;
            let _ = server.wait().await;
            return Err(LaunchError::GameStart(error.to_string()));
        }
    };
    if let Err(error) = job.assign(game.as_raw_handle()) {
        let mut game = game;
        let _ = game.kill();
        let _ = tokio::task::spawn_blocking(move || game.wait()).await;
        let _ = server.kill().await;
        let _ = server.wait().await;
        return Err(LaunchError::Prepare(format!(
            "assign game to ownership job: {error}"
        )));
    }

    Ok(ManagedLaunch {
        game,
        server,
        console_viewer,
        profile_directory: profile_directory.to_owned(),
        server_data_directory: server_data.data_root,
        http_port: config.http_port,
        https_port: config.https_port,
        http_endpoint,
        https_endpoint: format!("https://127.0.0.1:{}", config.https_port),
        log_pumps,
        fallback_guard,
        started_at: std::time::Instant::now(),
        game_exit_code: None,
        _job: job,
    })
}

fn spawn_console_viewer(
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
    server: &mut ServerChild,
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
    use tempfile::tempdir;

    use super::{LaunchError, classify_server_exit, prepare_client_config};
    use crate::server_data::{DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT};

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
}
