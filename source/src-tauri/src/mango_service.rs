//! Managed invocation of the project's narrow official-Mango worker.
//!
//! The worker exposes validated commands only; this service never accepts a
//! shell string or arbitrary executable arguments from the web view. The
//! native Steam CDN prefetcher fills Mango's exact chunk cache format, then the
//! native single-pass unpacker assembles it on all available CPU cores. Mango
//! provides manifest/depot-key metadata and remains the automatic fallback
//! materializer, with a wider libuv pool and no redundant verification pass.
//! Mango stdout/stderr are mirrored into the acquisition log and parsed for
//! real per-chunk completions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::CREATE_NO_WINDOW;
use crate::base_cache::is_reusable_base;
use crate::cancel::CancelFlag;
use crate::disk_space::{DiskSpaceShortfall, available_bytes};
use crate::log_rotation::RotatingLog;
use crate::process_job::ProcessJob;
use crate::steam_cdn::{
    DEFAULT_CDN_CONCURRENCY, SteamChunk, mango_chunk_cache_directory, parse_manifest_chunks,
    prefetch_missing_chunks,
};
use crate::steam_unpack::{
    SteamManifest, SteamUnpackError, UnpackProgress, UnpackSummary, parse_manifest,
    unpack_steam_base,
};

const STDERR_TAIL_LINES: usize = 80;
const BASE_ACQUISITION_HEADROOM_BYTES: u64 = 5_000_000_000;
const MAX_NATIVE_CORRUPT_CHUNK_RETRIES: usize = 2;
const LOG_PUMP_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_NODE_THREAD_POOL_SIZE: usize = 32;

#[derive(Debug, Clone)]
pub struct SteamBaseRequest {
    /// Launcher root. Disk preflight and ENOSPC guidance name this folder.
    pub root_directory: PathBuf,
    pub node_executable: PathBuf,
    /// `run-mango.js` shipped with the launcher worker.
    pub worker_entry: PathBuf,
    /// Mango working/cache directory. Reusing it allows resuming downloads.
    pub working_directory: PathBuf,
    /// Absolute per-manifest target directory. It may already exist after a
    /// cancelled or interrupted Mango run; Mango reopens its files for writing
    /// and reuses every complete chunk in its working chunk cache.
    pub install_directory: PathBuf,
    pub depot_id: String,
    pub manifest_id: String,
    pub log_file: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MangoSummary {
    pub depot_id: String,
    pub manifest_id: String,
    pub install_directory: String,
    pub log_file: String,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MangoProgressPhase {
    AcquiringBase,
    VerifyingBase,
    UnpackingBase,
    /// Native single-pass assembly reports logical output bytes for percent,
    /// speed and ETA. The Mango `UnpackingBase` phase remains indeterminate.
    NativeUnpackingBase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MangoProgress {
    pub phase: MangoProgressPhase,
    pub chunks_done: u64,
    pub chunks_total: Option<u64>,
    /// Logical bytes in completed chunks (the original size recorded by the
    /// manifest), not the compressed/encrypted cache storage size.
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
}

#[derive(Debug, Error)]
pub enum MangoError {
    #[error("invalid Mango request: {0}")]
    Invalid(String),
    #[error("Mango could not be started: {0}")]
    Start(String),
    #[error("Mango worker failed with {status}")]
    Exit { status: String, stderr_tail: String },
    #[error("{0}")]
    InsufficientDiskSpace(DiskSpaceShortfall),
    #[error("Mango acquisition was cancelled; its chunk cache is retained for resume")]
    Cancelled,
    #[error("native Steam base unpacking failed: {0}")]
    NativeUnpack(String),
}

type SharedLog = Arc<Mutex<RotatingLog>>;
type SharedStderrTail = Arc<Mutex<VecDeque<String>>>;
type SharedProgress<F> = Arc<Mutex<F>>;

#[derive(Debug, Clone)]
struct MangoPlan {
    chunks: Vec<SteamChunk>,
    sizes: HashMap<String, u64>,
    total_bytes: u64,
}

impl MangoPlan {
    fn from_json(bytes: &[u8]) -> Option<Self> {
        let parsed = parse_manifest_chunks(bytes).ok()?;
        let sizes = parsed
            .chunks
            .iter()
            .map(|chunk| (chunk.sha.clone(), chunk.original_bytes))
            .collect();
        Some(Self {
            chunks: parsed.chunks,
            sizes,
            total_bytes: parsed.total_bytes,
        })
    }

    fn chunk_count(&self) -> u64 {
        self.sizes.len() as u64
    }
}

struct MangoProgressTracker {
    depot_id: String,
    plan: Option<MangoPlan>,
    completed: HashSet<String>,
    chunks_done: u64,
    bytes_done: u64,
    phase: MangoProgressPhase,
}

impl MangoProgressTracker {
    fn new(plan: Option<MangoPlan>, working_directory: &Path, depot_id: &str) -> Self {
        let mut completed = HashSet::new();
        if let Some(plan) = &plan {
            let directory = chunk_cache_directory(working_directory, depot_id);
            if let Ok(entries) = fs::read_dir(directory) {
                for entry in entries.flatten() {
                    if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                        continue;
                    }
                    let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                        continue;
                    };
                    if plan.sizes.contains_key(&name) {
                        completed.insert(name);
                    }
                }
            }
        }
        let bytes_done = plan.as_ref().map_or(0, |plan| {
            completed
                .iter()
                .filter_map(|sha| plan.sizes.get(sha))
                .fold(0_u64, |total, size| total.saturating_add(*size))
        });
        let chunks_done = completed.len() as u64;
        // Verification is now explicit: a full cache is not the same thing as
        // a completed verification pass. Only Mango's "Verifying chunks" line
        // (or the fallback caller before that command) enters VerifyingBase.
        let phase = MangoProgressPhase::AcquiringBase;
        Self {
            depot_id: depot_id.to_owned(),
            plan,
            completed,
            chunks_done,
            bytes_done,
            phase,
        }
    }

    fn snapshot(&self) -> MangoProgress {
        let (chunks_total, bytes_done, bytes_total) = match &self.plan {
            Some(plan) => (
                Some(plan.chunk_count()),
                Some(self.bytes_done),
                Some(plan.total_bytes),
            ),
            None => (None, None, None),
        };
        MangoProgress {
            phase: self.phase,
            chunks_done: self.chunks_done,
            chunks_total,
            bytes_done,
            bytes_total,
        }
    }

    /// Returns true when the visible progress changed. Mango prints one
    /// `Got 200` line after successfully writing each chunk; retries and other
    /// status lines do not count. Repeated lines for the same chunk are
    /// deduplicated.
    fn observe_line(&mut self, line: &str) -> bool {
        let line = line.trim_end_matches('\r').trim();
        if line == "All chunks are downloaded. Finishing install..." {
            if self.phase == MangoProgressPhase::UnpackingBase {
                return false;
            }
            self.phase = MangoProgressPhase::UnpackingBase;
            return true;
        }
        if line.starts_with("Verifying chunks") {
            if self.phase != MangoProgressPhase::AcquiringBase {
                return false;
            }
            self.phase = MangoProgressPhase::VerifyingBase;
            return true;
        }
        let Some(rest) = line.strip_prefix("depot/") else {
            return false;
        };
        let Some((depot_id, rest)) = rest.split_once("/chunk/") else {
            return false;
        };
        if depot_id != self.depot_id {
            return false;
        }
        let Some((sha, outcome)) = rest.split_once(": ") else {
            return false;
        };
        if outcome.trim() != "Got 200" {
            return false;
        }
        let sha = sha.to_ascii_lowercase();
        if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let Some(plan) = &self.plan else {
            // Without manifest metadata there is no trustworthy byte total or
            // percentage, but the count of unique completed chunks is real.
            if !self.completed.insert(sha) {
                return false;
            }
            self.chunks_done = self.chunks_done.saturating_add(1);
            return true;
        };
        let Some(size) = plan.sizes.get(&sha) else {
            return false;
        };
        if !self.completed.insert(sha) {
            return false;
        }
        self.phase = MangoProgressPhase::AcquiringBase;
        self.chunks_done = self.chunks_done.saturating_add(1);
        self.bytes_done = self.bytes_done.saturating_add(*size);
        true
    }
}

fn require_digits(value: &str, label: &str) -> Result<(), MangoError> {
    if value.is_empty() || value.len() > 24 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(MangoError::Invalid(format!(
            "{label} must contain digits only"
        )));
    }
    Ok(())
}

fn require_absolute_windows_path(path: &Path, label: &str) -> Result<(), MangoError> {
    let text = path
        .to_str()
        .ok_or_else(|| MangoError::Invalid(format!("{label} is not valid UTF-8")))?;
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
        || text.contains('\0')
        || text.split(['\\', '/']).any(|part| part == "..")
    {
        return Err(MangoError::Invalid(format!(
            "{label} must be an absolute Windows path without parent traversal"
        )));
    }
    Ok(())
}

fn validate_request(request: &SteamBaseRequest) -> Result<(), MangoError> {
    require_digits(&request.depot_id, "depot ID")?;
    require_digits(&request.manifest_id, "manifest ID")?;
    for (label, path) in [
        ("launcher root", &request.root_directory),
        ("Node executable", &request.node_executable),
        ("worker entry", &request.worker_entry),
        ("Mango working directory", &request.working_directory),
        ("base install directory", &request.install_directory),
        ("Mango log file", &request.log_file),
    ] {
        require_absolute_windows_path(path, label)?;
    }
    // An existing target is valid: Mango's download-and-install opens each
    // destination file with truncation and writes all cached/new chunks again.
    // Only the completion marker decides whether materialization is done.
    if !request.node_executable.is_file() {
        return Err(MangoError::Invalid("Node executable is missing".to_owned()));
    }
    if !request.worker_entry.is_file() {
        return Err(MangoError::Invalid("worker entry is missing".to_owned()));
    }
    if !request.working_directory.is_dir() {
        return Err(MangoError::Invalid(
            "Mango working directory is missing".to_owned(),
        ));
    }
    Ok(())
}

fn chunk_cache_directory(working_directory: &Path, depot_id: &str) -> PathBuf {
    mango_chunk_cache_directory(working_directory, depot_id)
}

#[cfg(test)]
fn has_cached_chunks(working_directory: &Path, depot_id: &str) -> bool {
    fs::read_dir(chunk_cache_directory(working_directory, depot_id))
        .map(|mut entries| entries.any(|entry| entry.is_ok()))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkPruneOutcome {
    Removed,
    Absent,
    BaseNotComplete,
}

/// Reclaim only Mango's raw chunk directory after the unpacked base has been
/// hash-referenced by a valid completion record for this exact depot/manifest.
/// A missing or invalid record means the base may be incomplete, failed or
/// paused, so every chunk is retained for resume.
pub(crate) fn prune_raw_chunks_after_base_completion(
    install_directory: &Path,
    working_directory: &Path,
    depot_id: &str,
    manifest_id: &str,
) -> Result<ChunkPruneOutcome, String> {
    if !is_reusable_base(install_directory, depot_id, manifest_id) {
        return Ok(ChunkPruneOutcome::BaseNotComplete);
    }
    let chunk_directory = chunk_cache_directory(working_directory, depot_id);
    let metadata = match fs::symlink_metadata(&chunk_directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ChunkPruneOutcome::Absent);
        }
        Err(error) => {
            return Err(format!(
                "inspect raw chunk cache {}: {error}",
                chunk_directory.display()
            ));
        }
    };
    if !metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&chunk_directory, &metadata)
    {
        return Err(format!(
            "refusing to prune raw chunk cache that is not a normal directory: {}",
            chunk_directory.display()
        ));
    }
    fs::remove_dir_all(&chunk_directory).map_err(|error| {
        format!(
            "remove completed raw chunk cache {}: {error}",
            chunk_directory.display()
        )
    })?;
    Ok(ChunkPruneOutcome::Removed)
}

fn append_log_note(log: &SharedLog, line: &str) {
    if let Ok(mut file) = log.lock() {
        let _ = file.write_line(line);
    }
}

fn log_line(log: &SharedLog, line: &str) -> io::Result<()> {
    let mut file = log
        .lock()
        .map_err(|_| io::Error::other("Mango log lock was poisoned"))?;
    file.write_line(line)
}

async fn pump_lines<R: AsyncRead + Unpin>(
    reader: R,
    log: SharedLog,
    lines: UnboundedSender<String>,
    stderr_tail: Option<SharedStderrTail>,
) -> io::Result<()> {
    let mut reader = BufReader::new(reader).lines();
    let mut first_log_error = None;
    while let Some(line) = reader.next_line().await? {
        if let Some(tail) = &stderr_tail {
            let mut tail = tail.lock().unwrap_or_else(|error| error.into_inner());
            while tail.len() >= STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line.clone());
        }
        if let Err(error) = log_line(&log, &line)
            && first_log_error.is_none()
        {
            first_log_error = Some(error);
            // Keep consuming the pipe and updating stderr_tail even when the
            // launcher log cannot be written. A child blocked on a full stderr
            // pipe could otherwise fail with EPIPE and lose its ENOSPC detail.
        }
        let _ = lines.send(line);
    }
    match first_log_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

struct WorkerProcess {
    child: Child,
    stdout_task: JoinHandle<io::Result<()>>,
    stderr_task: JoinHandle<io::Result<()>>,
    lines: UnboundedReceiver<String>,
    stderr_tail: SharedStderrTail,
    job: Option<ProcessJob>,
}

impl WorkerProcess {
    fn release_job(&mut self) {
        // Closing the last job handle terminates every process in the tree,
        // including descendants that inherited stdout/stderr pipe handles.
        self.job.take();
    }
}

fn node_thread_pool_size(available_cores: usize) -> usize {
    available_cores.clamp(1, MAX_NODE_THREAD_POOL_SIZE)
}

fn configured_node_thread_pool_size() -> usize {
    std::thread::available_parallelism()
        .map(|cores| node_thread_pool_size(cores.get()))
        .unwrap_or(1)
}

async fn spawn_worker(
    request: &SteamBaseRequest,
    arguments: &[&str],
    log: SharedLog,
) -> Result<WorkerProcess, MangoError> {
    let job = ProcessJob::kill_on_close()
        .map_err(|error| MangoError::Start(format!("create process job: {error}")))?;
    let mut command = Command::new(&request.node_executable);
    command
        .arg(&request.worker_entry)
        .args(arguments)
        .current_dir(&request.working_directory)
        // Mango's own worker pool is derived from the CPU count, but libuv's
        // fs promises default to only four threads. Give every Mango child
        // (including metadata/key helpers) the same bounded native width.
        .env(
            "UV_THREADPOOL_SIZE",
            configured_node_thread_pool_size().to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|error| MangoError::Start(error.to_string()))?;
    let Some(handle) = child.raw_handle() else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(MangoError::Start(
            "worker process has no handle for ownership".to_owned(),
        ));
    };
    if let Err(error) = job.assign(handle) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(MangoError::Start(format!(
            "assign worker to ownership job: {error}"
        )));
    }
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(MangoError::Start(
            "worker stdout pipe was not available".to_owned(),
        ));
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(MangoError::Start(
            "worker stderr pipe was not available".to_owned(),
        ));
    };
    let (sender, lines) = unbounded_channel();
    let stdout_log = log.clone();
    let stdout_sender = sender.clone();
    let stderr_tail: SharedStderrTail = Arc::new(Mutex::new(VecDeque::new()));
    let stdout_task =
        tokio::spawn(async move { pump_lines(stdout, stdout_log, stdout_sender, None).await });
    let stderr_capture = stderr_tail.clone();
    let stderr_task =
        tokio::spawn(async move { pump_lines(stderr, log, sender, Some(stderr_capture)).await });
    Ok(WorkerProcess {
        child,
        stdout_task,
        stderr_task,
        lines,
        stderr_tail,
        job: Some(job),
    })
}

async fn wait_for_cancel(cancel: Option<&CancelFlag>) {
    match cancel {
        Some(flag) => flag.requested().await,
        None => std::future::pending::<()>().await,
    }
}

/// Wait for the owned worker, or kill only that child when cancellation wins.
/// `Ok(None)` means cancellation stopped the child and the caller must return
/// the resumable cancellation outcome after draining the log pumps.
async fn wait_for_child(
    child: &mut Child,
    cancel: Option<&CancelFlag>,
) -> Result<Option<ExitStatus>, MangoError> {
    if let Some(flag) = cancel {
        tokio::select! {
            biased;
            () = flag.requested() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                Ok(None)
            }
            status = child.wait() => status
                .map(Some)
                .map_err(|error| MangoError::Start(format!("wait for Mango: {error}"))),
        }
    } else {
        child
            .wait()
            .await
            .map(Some)
            .map_err(|error| MangoError::Start(format!("wait for Mango: {error}")))
    }
}

async fn join_log_pump(task: JoinHandle<io::Result<()>>, stream: &str) -> Result<(), MangoError> {
    let mut task = task;
    match tokio::time::timeout(LOG_PUMP_JOIN_TIMEOUT, &mut task).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(MangoError::Start(format!(
            "{stream} logging pipe failed: {error}"
        ))),
        Ok(Err(error)) => Err(MangoError::Start(format!(
            "{stream} logging task failed: {error}"
        ))),
        Err(_) => {
            task.abort();
            let _ = task.await;
            Err(MangoError::Start(format!(
                "{stream} logging task did not finish within {} seconds",
                LOG_PUMP_JOIN_TIMEOUT.as_secs()
            )))
        }
    }
}

async fn stop_log_pumps(process: &mut WorkerProcess) {
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let _ = (&mut process.stdout_task).await;
        let _ = (&mut process.stderr_task).await;
    })
    .await;
}

fn worker_stderr_tail(worker: &WorkerProcess) -> String {
    worker
        .stderr_tail
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn stderr_reports_no_space(stderr_tail: &str) -> bool {
    let lower = stderr_tail.to_ascii_lowercase();
    lower.contains("enospc") || lower.contains("no space left on device")
}

fn raw_chunk_bytes(chunk: &SteamChunk) -> u64 {
    chunk
        .compressed_bytes
        .filter(|bytes| *bytes > 0)
        .unwrap_or(chunk.original_bytes)
}

/// Free bytes needed before a missing base starts prefetching. Existing
/// non-empty raw chunks are already occupying disk and are not counted again.
fn base_acquisition_requirement_with_present(
    plan: &MangoPlan,
    present_chunks: &HashSet<String>,
) -> u64 {
    let remaining_chunks = plan
        .chunks
        .iter()
        .filter(|chunk| !present_chunks.contains(&chunk.sha))
        .fold(0_u64, |total, chunk| {
            total.saturating_add(raw_chunk_bytes(chunk))
        });
    remaining_chunks
        .saturating_add(plan.total_bytes)
        .saturating_add(BASE_ACQUISITION_HEADROOM_BYTES)
}

fn present_raw_chunks(cache: &Path) -> HashSet<String> {
    let Ok(entries) = fs::read_dir(cache) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            (metadata.file_type().is_file() && metadata.len() > 0)
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect()
}

/// One blocking directory scan replaces one symlink_metadata syscall per chunk.
async fn base_acquisition_requirement(request: &SteamBaseRequest, plan: &MangoPlan) -> u64 {
    let cache = chunk_cache_directory(&request.working_directory, &request.depot_id);
    let present = tokio::task::spawn_blocking(move || present_raw_chunks(&cache))
        .await
        .unwrap_or_default();
    base_acquisition_requirement_with_present(plan, &present)
}

async fn ensure_base_acquisition_space(
    request: &SteamBaseRequest,
    plan: &MangoPlan,
) -> Result<u64, MangoError> {
    let required = base_acquisition_requirement(request, plan).await;
    let available = available_bytes(&request.root_directory).map_err(|error| {
        MangoError::Start(format!(
            "check free disk space for {}: {error}",
            request.root_directory.display()
        ))
    })?;
    match base_space_shortfall(request, required, available) {
        Some(shortfall) => Err(MangoError::InsufficientDiskSpace(shortfall)),
        None => Ok(required),
    }
}

fn base_space_shortfall(
    request: &SteamBaseRequest,
    required: u64,
    available: u64,
) -> Option<DiskSpaceShortfall> {
    if available >= required {
        return None;
    }
    let headroom = crate::disk_space::format_gb(BASE_ACQUISITION_HEADROOM_BYTES);
    let message = format!(
        "Not enough free disk space in {}: about {} is required for the Steam base (remaining compressed chunks, unpacked base, and {} safety headroom), but only {} is available on that drive. Free space or change the launcher folder, then try again. Verified chunks already downloaded remain cached for Resume.",
        request.root_directory.display(),
        crate::disk_space::format_gb(required),
        headroom,
        crate::disk_space::format_gb(available),
    );
    let mut shortfall = DiskSpaceShortfall::new(
        &request.root_directory,
        Some(required),
        Some(available),
        None,
        message,
    );
    shortfall.detail = Some(shortfall.requirement_summary());
    Some(shortfall)
}

fn classify_worker_failure(
    request: &SteamBaseRequest,
    status: &ExitStatus,
    stderr_tail: String,
    required_bytes: Option<u64>,
) -> MangoError {
    classify_worker_output(request, status.to_string(), stderr_tail, required_bytes)
}

fn classify_worker_output(
    request: &SteamBaseRequest,
    status_text: String,
    stderr_tail: String,
    required_bytes: Option<u64>,
) -> MangoError {
    if !stderr_reports_no_space(&stderr_tail) {
        return MangoError::Exit {
            status: status_text,
            stderr_tail,
        };
    }
    let available = available_bytes(&request.root_directory).ok();
    let available_text = available
        .map(crate::disk_space::format_gb)
        .unwrap_or_else(|| "unknown (free space could not be queried)".to_owned());
    let size_text = required_bytes
        .map(|bytes| {
            format!(
                " About {} was estimated for the cached chunks, unpacked base, and safety headroom.",
                crate::disk_space::format_gb(bytes)
            )
        })
        .unwrap_or_default();
    let message = format!(
        "Not enough free disk space in {}: Mango ran out of space while unpacking the base (ENOSPC). Current free space on that drive is {}.{} Already-downloaded chunks remain cached for Resume: free space or change the launcher folder, then Resume.",
        request.root_directory.display(),
        available_text,
        size_text,
    );
    MangoError::InsufficientDiskSpace(DiskSpaceShortfall::new(
        &request.root_directory,
        required_bytes,
        available,
        (!stderr_tail.is_empty()).then_some(stderr_tail),
        message,
    ))
}

async fn run_worker_logged(
    request: &SteamBaseRequest,
    arguments: &[&str],
    log: SharedLog,
    cancel: Option<&CancelFlag>,
) -> Result<(), MangoError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(MangoError::Cancelled);
    }
    let mut worker = spawn_worker(request, arguments, log).await?;
    let status = loop {
        tokio::select! {
            biased;
            () = wait_for_cancel(cancel) => {
                let _ = wait_for_child(&mut worker.child, cancel).await;
                worker.release_job();
                stop_log_pumps(&mut worker).await;
                return Err(MangoError::Cancelled);
            }
            line = worker.lines.recv() => {
                if line.is_none() {
                    break wait_for_child(&mut worker.child, cancel).await?;
                }
            }
            status = wait_for_child(&mut worker.child, cancel) => {
                break status?;
            }
        }
    };
    let Some(status) = status else {
        worker.release_job();
        stop_log_pumps(&mut worker).await;
        return Err(MangoError::Cancelled);
    };
    let stderr_tail = worker_stderr_tail(&worker);
    worker.release_job();
    let stdout_result = join_log_pump(worker.stdout_task, "Mango stdout").await;
    let stderr_result = join_log_pump(worker.stderr_task, "Mango stderr").await;
    let log_error = stderr_result.err().or_else(|| stdout_result.err());
    if !status.success() {
        // Worker exit classification, especially ENOSPC, takes precedence over
        // a launcher-side log write failure.
        return Err(classify_worker_failure(request, &status, stderr_tail, None));
    }
    match log_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn manifest_json_path(request: &SteamBaseRequest) -> PathBuf {
    request
        .working_directory
        .join(format!("{}_{}.json", request.depot_id, request.manifest_id))
}

async fn read_plan(path: PathBuf) -> Option<MangoPlan> {
    tokio::task::spawn_blocking(move || {
        fs::read(path)
            .ok()
            .and_then(|bytes| MangoPlan::from_json(&bytes))
    })
    .await
    .ok()
    .flatten()
}

async fn load_or_create_plan(
    request: &SteamBaseRequest,
    log: &SharedLog,
    cancel: Option<&CancelFlag>,
) -> Result<Option<MangoPlan>, MangoError> {
    let path = manifest_json_path(request);
    // A validated export is already the complete chunk plan. Do not spawn two
    // Node workers (and re-export the same manifest) on every resumed or
    // native-prefetch run when the cached JSON parses cleanly.
    if let Some(plan) = read_plan(path.clone()).await {
        return Ok(Some(plan));
    }
    // Missing or invalid cache: run Mango's metadata steps. `download-manifest`
    // reuses the cached `.manifest` when present, and `to-json` exports the
    // exact lowercase SHA-1 chunk list/sizes from it. Failure here is
    // non-fatal: Mango's original download-and-install remains the fallback.
    for arguments in [
        [
            "download-manifest",
            request.depot_id.as_str(),
            request.manifest_id.as_str(),
        ],
        [
            "to-json",
            request.depot_id.as_str(),
            request.manifest_id.as_str(),
        ],
    ] {
        match run_worker_logged(request, &arguments, log.clone(), cancel).await {
            Ok(()) => {}
            Err(MangoError::Cancelled) => return Err(MangoError::Cancelled),
            Err(error @ MangoError::InsufficientDiskSpace(_)) => return Err(error),
            Err(error) => {
                append_log_note(
                    log,
                    &format!(
                        "[openwf] Mango manifest metadata was unavailable ({}): {error}",
                        arguments[0]
                    ),
                );
                return Ok(None);
            }
        }
    }
    match read_plan(path).await {
        Some(plan) => Ok(Some(plan)),
        None => {
            append_log_note(
                log,
                "[openwf] Mango manifest JSON was unavailable or invalid; falling back to Mango download-and-install.",
            );
            Ok(None)
        }
    }
}

/// Run official Mango through our worker in one owned process tree until exit.
pub async fn acquire_steam_base(request: &SteamBaseRequest) -> Result<MangoSummary, MangoError> {
    acquire_steam_base_controlled(request, None, |_| {}).await
}

/// Resume safely into an existing incomplete target and reuse Mango's chunk
/// cache. Cancellation stops only the worker child we spawned; its complete
/// chunks and partial materialized files remain for the next attempt. A clean
/// native prefetch first attempts single-pass multi-core assembly. Mango is
/// still the manifest/key provider and is the fallback: its child gets a wider
/// libuv pool, the redundant verify-chunks pre-pass is skipped, and only a
/// download-and-install chunk failure triggers one verify/retry cycle.
pub async fn acquire_steam_base_controlled<F>(
    request: &SteamBaseRequest,
    cancel: Option<&CancelFlag>,
    progress: F,
) -> Result<MangoSummary, MangoError>
where
    F: FnMut(&MangoProgress) + Send,
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(MangoError::Cancelled);
    }
    validate_request(request)?;
    if let Some(parent) = request.log_file.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| MangoError::Start(format!("create log directory: {error}")))?;
    }
    let log = RotatingLog::open(&request.log_file)
        .map_err(|error| MangoError::Start(format!("open Mango log: {error}")))?;
    let log: SharedLog = Arc::new(Mutex::new(log));
    let progress: SharedProgress<F> = Arc::new(Mutex::new(progress));

    let plan = load_or_create_plan(request, &log, cancel).await?;
    let mut required_bytes = None;
    let mut prefetch_ready = false;
    if let Some(plan) = &plan {
        required_bytes = Some(ensure_base_acquisition_space(request, plan).await?);
        let chunks = plan.chunks.clone();
        let prefetch = prefetch_missing_chunks(
            &request.working_directory,
            &request.depot_id,
            &chunks,
            DEFAULT_CDN_CONCURRENCY,
            cancel,
            |prefetch| {
                publish_progress(
                    &progress,
                    &MangoProgress {
                        phase: MangoProgressPhase::AcquiringBase,
                        chunks_done: prefetch.chunks_done,
                        chunks_total: Some(prefetch.chunks_total),
                        bytes_done: Some(prefetch.bytes_done),
                        bytes_total: Some(prefetch.bytes_total),
                    },
                );
            },
        )
        .await;
        match prefetch {
            Ok(summary) => {
                prefetch_ready = true;
                let best_host = summary
                    .hosts
                    .first()
                    .map(|host| {
                        format!(
                            "; best edge {} at {} ms, {} host attempt(s) failed over",
                            host.base_url,
                            host.average_latency_ms,
                            summary.hosts.iter().map(|host| host.failures).sum::<u64>()
                        )
                    })
                    .unwrap_or_default();
                append_log_note(
                    &log,
                    &format!(
                        "[openwf] Native Steam CDN prefetch finished: {} downloaded, {} reused, {} wire bytes in {} ms{}{}. All raw chunks are available for native single-pass unpacking.",
                        summary.chunks_downloaded,
                        summary.chunks_cached,
                        summary.wire_bytes,
                        summary.elapsed_ms,
                        if summary.used_fallback_hosts {
                            " using Mango's HTTPS fallback hosts"
                        } else {
                            ""
                        },
                        best_host
                    ),
                );
            }
            Err(error) if error.is_cancelled() => return Err(MangoError::Cancelled),
            Err(error) => {
                append_log_note(
                    &log,
                    &format!(
                        "[openwf] Native Steam CDN prefetch could not complete: {error}. Falling back to Mango's download-and-install."
                    ),
                );
            }
        }
    }

    if prefetch_ready && let Some(plan) = &plan {
        match try_native_materialization(request, plan, &log, cancel, &progress).await? {
            NativeMaterialization::Complete => {
                return Ok(MangoSummary {
                    depot_id: request.depot_id.clone(),
                    manifest_id: request.manifest_id.clone(),
                    install_directory: request.install_directory.to_string_lossy().into_owned(),
                    log_file: request.log_file.to_string_lossy().into_owned(),
                    exit_code: Some(0),
                });
            }
            NativeMaterialization::Fallback(reason) => {
                append_log_note(
                    &log,
                    &format!(
                        "[openwf] Native single-pass unpacking was unavailable ({reason}). Falling back to Mango download-and-install with UV_THREADPOOL_SIZE={}.",
                        configured_node_thread_pool_size()
                    ),
                );
            }
        }
    }

    // Mango's own materializer is the fallback. Do not run its expensive
    // verify-chunks prepass here: freshly prefetched and reused chunks go
    // straight to download-and-install. Only if that command reports a cached
    // chunk problem do we let Mango remove bad entries, verify, and retry once.
    let exit_code = run_mango_fallback_with(
        |verify_first| {
            let request = request.clone();
            let plan = plan.clone();
            let log = log.clone();
            let progress = Arc::clone(&progress);
            let cancel = cancel.cloned();
            async move {
                if verify_first {
                    publish_progress(
                        &progress,
                        &MangoProgress {
                            phase: MangoProgressPhase::VerifyingBase,
                            chunks_done: 0,
                            chunks_total: plan.as_ref().map(MangoPlan::chunk_count),
                            bytes_done: Some(0),
                            bytes_total: plan.as_ref().map(|plan| plan.total_bytes),
                        },
                    );
                    run_worker_logged(
                        &request,
                        &["verify-chunks", &request.depot_id],
                        log.clone(),
                        cancel.as_ref(),
                    )
                    .await?;
                }

                let mut tracker =
                    MangoProgressTracker::new(plan, &request.working_directory, &request.depot_id);
                publish_progress(&progress, &tracker.snapshot());
                let install_directory = request.install_directory.to_string_lossy().into_owned();
                let arguments = [
                    "download-and-install",
                    request.depot_id.as_str(),
                    request.manifest_id.as_str(),
                    install_directory.as_str(),
                ];
                let mut worker = spawn_worker(&request, &arguments, log).await?;
                let status = loop {
                    tokio::select! {
                        biased;
                        () = wait_for_cancel(cancel.as_ref()) => {
                            let _ = wait_for_child(&mut worker.child, cancel.as_ref()).await;
                            worker.release_job();
                            stop_log_pumps(&mut worker).await;
                            return Err(MangoError::Cancelled);
                        }
                        line = worker.lines.recv() => {
                            match line {
                                Some(line) => {
                                    if tracker.observe_line(&line) {
                                        publish_progress(&progress, &tracker.snapshot());
                                    }
                                }
                                None => break wait_for_child(&mut worker.child, cancel.as_ref()).await?,
                            }
                        }
                        status = wait_for_child(&mut worker.child, cancel.as_ref()) => {
                            break status?;
                        }
                    }
                };
                let Some(status) = status else {
                    worker.release_job();
                    stop_log_pumps(&mut worker).await;
                    return Err(MangoError::Cancelled);
                };
                let stderr_tail = worker_stderr_tail(&worker);
                worker.release_job();
                let stdout_result = join_log_pump(worker.stdout_task, "Mango stdout").await;
                let stderr_result = join_log_pump(worker.stderr_task, "Mango stderr").await;
                let log_error = stderr_result.err().or_else(|| stdout_result.err());
                if !status.success() {
                    return Err(classify_worker_failure(
                        &request,
                        &status,
                        stderr_tail,
                        required_bytes,
                    ));
                }
                if let Some(error) = log_error {
                    return Err(error);
                }
                Ok(status.code())
            }
        },
        &log,
        cancel,
    )
    .await?;
    Ok(MangoSummary {
        depot_id: request.depot_id.clone(),
        manifest_id: request.manifest_id.clone(),
        install_directory: request.install_directory.to_string_lossy().into_owned(),
        log_file: request.log_file.to_string_lossy().into_owned(),
        exit_code,
    })
}

fn publish_progress<F>(progress: &SharedProgress<F>, update: &MangoProgress)
where
    F: FnMut(&MangoProgress) + Send,
{
    let mut callback = progress
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    callback(update);
}

enum NativeMaterialization {
    Complete,
    Fallback(String),
}

fn decode_depot_key(text: &str) -> Option<[u8; 32]> {
    let bytes = text.trim().as_bytes();
    if bytes.len() != 64 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let nibble = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut key = [0_u8; 32];
    for (index, [high, low]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        key[index] = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(key)
}

enum DepotKeyLookup {
    Available([u8; 32]),
    Unavailable(String),
    Cancelled,
}

async fn native_depot_key(
    request: &SteamBaseRequest,
    log: &SharedLog,
    cancel: Option<&CancelFlag>,
) -> DepotKeyLookup {
    let key_file = request
        .working_directory
        .join("depot")
        .join(&request.depot_id)
        .join("key.txt");
    match fs::read_to_string(&key_file) {
        Ok(text) => {
            if let Some(key) = decode_depot_key(&text) {
                return DepotKeyLookup::Available(key);
            }
            if let Err(error) = fs::remove_file(&key_file) {
                return DepotKeyLookup::Unavailable(format!(
                    "Mango's cached depot key is malformed and could not be removed for a clean lookup: {error}"
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return DepotKeyLookup::Unavailable(format!(
                "Mango's depot key cache could not be read: {error}"
            ));
        }
    }
    match run_worker_logged(
        request,
        &["get-depot-key", &request.depot_id],
        log.clone(),
        cancel,
    )
    .await
    {
        Ok(()) => {}
        Err(MangoError::Cancelled) => return DepotKeyLookup::Cancelled,
        Err(error) => {
            return DepotKeyLookup::Unavailable(format!(
                "Mango's depot key lookup did not complete: {error}"
            ));
        }
    }
    match fs::read_to_string(&key_file) {
        Ok(text) => match decode_depot_key(&text) {
            Some(key) => DepotKeyLookup::Available(key),
            None => {
                let cleanup = fs::remove_file(&key_file)
                    .map(|()| String::new())
                    .unwrap_or_else(|error| format!(" (and it could not be removed: {error})"));
                DepotKeyLookup::Unavailable(format!(
                    "Mango returned a malformed 32-byte depot key{cleanup}"
                ))
            }
        },
        Err(error) => DepotKeyLookup::Unavailable(format!(
            "Mango's depot key cache was unavailable after lookup: {error}"
        )),
    }
}

fn mango_progress_from_native(sample: &UnpackProgress) -> MangoProgress {
    MangoProgress {
        phase: if sample.verifying_files {
            // The native assembler has finished writing bytes and is now
            // hashing the assembled files. This is a processing-only phase:
            // the UI switches to an indeterminate bar and elapsed time rather
            // than leaving unpacking frozen at 100 percent.
            MangoProgressPhase::VerifyingBase
        } else {
            MangoProgressPhase::NativeUnpackingBase
        },
        chunks_done: sample.chunks_done,
        chunks_total: Some(sample.chunks_total),
        bytes_done: Some(sample.bytes_done),
        bytes_total: Some(sample.bytes_total),
    }
}

async fn run_native_unpack<F>(
    request: &SteamBaseRequest,
    manifest: Arc<SteamManifest>,
    key: [u8; 32],
    cancel: Option<&CancelFlag>,
    progress: &SharedProgress<F>,
) -> Result<Result<UnpackSummary, SteamUnpackError>, MangoError>
where
    F: FnMut(&MangoProgress) + Send,
{
    let chunk_directory = chunk_cache_directory(&request.working_directory, &request.depot_id);
    let install_directory = request.install_directory.clone();
    let cancel = cancel.cloned();
    let (sender, mut receiver) = unbounded_channel::<UnpackProgress>();
    let task = tokio::task::spawn_blocking(move || {
        unpack_steam_base(
            &manifest,
            &key,
            &chunk_directory,
            &install_directory,
            cancel.as_ref(),
            &|sample: UnpackProgress| {
                // The async owner drains this channel and calls the non-Send
                // job callback. Sending never blocks decompression workers.
                let _ = sender.send(sample);
            },
        )
    });
    while let Some(sample) = receiver.recv().await {
        let update = mango_progress_from_native(&sample);
        publish_progress(progress, &update);
    }
    match task.await {
        Ok(result) => Ok(result),
        Err(error) => Err(MangoError::NativeUnpack(format!(
            "unpacker worker task failed: {error}"
        ))),
    }
}

async fn try_native_materialization<F>(
    request: &SteamBaseRequest,
    plan: &MangoPlan,
    log: &SharedLog,
    cancel: Option<&CancelFlag>,
    progress: &SharedProgress<F>,
) -> Result<NativeMaterialization, MangoError>
where
    F: FnMut(&MangoProgress) + Send,
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(MangoError::Cancelled);
    }
    let manifest_bytes = fs::read(manifest_json_path(request))
        .map_err(|error| MangoError::NativeUnpack(format!("read manifest JSON: {error}")))?;
    let manifest = match parse_manifest(&manifest_bytes) {
        Ok(manifest) => Arc::new(manifest),
        Err(error) if error.is_unsupported_format() => {
            return Ok(NativeMaterialization::Fallback(error.to_string()));
        }
        Err(error) => return Err(MangoError::NativeUnpack(error.to_string())),
    };
    let key = match native_depot_key(request, log, cancel).await {
        DepotKeyLookup::Available(key) => key,
        DepotKeyLookup::Unavailable(reason) => return Ok(NativeMaterialization::Fallback(reason)),
        DepotKeyLookup::Cancelled => return Err(MangoError::Cancelled),
    };

    let mut corrupt_retries = 0_usize;
    loop {
        let outcome =
            run_native_unpack(request, Arc::clone(&manifest), key, cancel, progress).await?;
        match outcome {
            Ok(summary) => {
                append_log_note(
                    log,
                    &format!(
                        "[openwf] Native single-pass unpacker assembled {} chunks into {} target files ({} placements, {} logical output bytes) on {} worker threads in {} ms. Mango verify-chunks and download-and-install were skipped.",
                        summary.chunks_verified,
                        summary.files_written,
                        summary.placements_written,
                        summary.bytes_written,
                        summary.threads,
                        summary.elapsed_ms
                    ),
                );
                return Ok(NativeMaterialization::Complete);
            }
            Err(SteamUnpackError::Cancelled) => return Err(MangoError::Cancelled),
            Err(SteamUnpackError::CorruptChunk { sha, reason }) => {
                append_log_note(
                    log,
                    &format!(
                        "[openwf] Native unpacker removed corrupt cached chunk {sha}: {reason}"
                    ),
                );
                if corrupt_retries >= MAX_NATIVE_CORRUPT_CHUNK_RETRIES {
                    return Ok(NativeMaterialization::Fallback(format!(
                        "cached chunk {sha} was still corrupt after {corrupt_retries} targeted re-fetch attempt(s)"
                    )));
                }
                let Some(chunk) = plan.chunks.iter().find(|chunk| chunk.sha == sha).cloned() else {
                    return Ok(NativeMaterialization::Fallback(format!(
                        "corrupt chunk {sha} is absent from the validated Mango plan"
                    )));
                };
                corrupt_retries += 1;
                append_log_note(
                    log,
                    &format!(
                        "[openwf] Re-fetching only corrupt chunk {sha} (attempt {corrupt_retries} of {MAX_NATIVE_CORRUPT_CHUNK_RETRIES}); all other cached chunks are reused."
                    ),
                );
                let refetch_progress = Arc::clone(progress);
                let refetch = prefetch_missing_chunks(
                    &request.working_directory,
                    &request.depot_id,
                    std::slice::from_ref(&chunk),
                    DEFAULT_CDN_CONCURRENCY,
                    cancel,
                    |sample| {
                        publish_progress(
                            &refetch_progress,
                            &MangoProgress {
                                phase: MangoProgressPhase::AcquiringBase,
                                chunks_done: sample.chunks_done,
                                chunks_total: Some(sample.chunks_total),
                                bytes_done: Some(sample.bytes_done),
                                bytes_total: Some(sample.bytes_total),
                            },
                        );
                    },
                )
                .await;
                match refetch {
                    Ok(summary) => append_log_note(
                        log,
                        &format!(
                            "[openwf] Targeted re-fetch completed for {sha}: {} chunk(s) downloaded, {} wire bytes.",
                            summary.chunks_downloaded, summary.wire_bytes
                        ),
                    ),
                    Err(error) if error.is_cancelled() => return Err(MangoError::Cancelled),
                    Err(error) => {
                        return Ok(NativeMaterialization::Fallback(format!(
                            "could not re-fetch corrupt chunk {sha}: {error}"
                        )));
                    }
                }
            }
            Err(SteamUnpackError::MissingChunk { sha }) => {
                return Ok(NativeMaterialization::Fallback(format!(
                    "cached chunk {sha} is missing"
                )));
            }
            Err(error) if error.is_unsupported_format() => {
                return Ok(NativeMaterialization::Fallback(error.to_string()));
            }
            Err(error) => return Err(MangoError::NativeUnpack(error.to_string())),
        }
    }
}

fn stderr_indicates_chunk_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("seems to have a problem")
        || (lower.contains("/chunk/")
            && (lower.contains("is missing")
                || lower.contains("hash mismatch")
                || lower.contains("compression type")))
}

fn mango_verify_retry_needed(error: &MangoError, verify_retry_used: bool) -> bool {
    !verify_retry_used
        && matches!(
            error,
            MangoError::Exit { stderr_tail, .. }
                if stderr_indicates_chunk_error(stderr_tail)
        )
}

async fn run_mango_fallback_with<R, F, Fut>(
    mut attempt: F,
    log: &SharedLog,
    cancel: Option<&CancelFlag>,
) -> Result<R, MangoError>
where
    F: FnMut(bool) -> Fut,
    Fut: Future<Output = Result<R, MangoError>>,
{
    match attempt(false).await {
        Ok(result) => Ok(result),
        Err(error) if mango_verify_retry_needed(&error, false) => {
            if cancel.is_some_and(CancelFlag::is_requested) {
                return Err(MangoError::Cancelled);
            }
            append_log_note(
                log,
                "[openwf] Mango download-and-install reported a cached chunk problem. Running Mango verify-chunks once, then retrying download-and-install once.",
            );
            attempt(true).await
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BASE_ACQUISITION_HEADROOM_BYTES, ChunkPruneOutcome, MangoError, MangoPlan,
        MangoProgressPhase, MangoProgressTracker, SharedLog, SteamBaseRequest, SteamChunk,
        base_acquisition_requirement, base_space_shortfall, classify_worker_output,
        configured_node_thread_pool_size, decode_depot_key, has_cached_chunks, load_or_create_plan,
        mango_progress_from_native, mango_verify_retry_needed, manifest_json_path,
        node_thread_pool_size, prune_raw_chunks_after_base_completion, run_mango_fallback_with,
        stderr_indicates_chunk_error, validate_request,
    };
    use crate::base_cache::write_completion;
    use crate::log_rotation::RotatingLog;
    use crate::steam_unpack::UnpackProgress;
    use std::collections::{HashMap, VecDeque};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn request() -> SteamBaseRequest {
        SteamBaseRequest {
            root_directory: PathBuf::from(r"E:\Launcher"),
            node_executable: PathBuf::from(r"E:\not-present\node.exe"),
            worker_entry: PathBuf::from(r"E:\not-present\run-mango.js"),
            working_directory: PathBuf::from(r"E:\not-present"),
            install_directory: PathBuf::from(r"E:\Launcher\cache\bases\230411-3355344869077358827"),
            depot_id: "230411".to_owned(),
            manifest_id: "3355344869077358827".to_owned(),
            log_file: PathBuf::from(r"E:\Launcher\logs\acquisition\mango-base.log"),
        }
    }

    #[test]
    fn rejects_shell_like_ids_relative_or_parent_paths() {
        let mut bad = request();
        bad.depot_id = "230411; calc".to_owned();
        assert!(matches!(
            validate_request(&bad),
            Err(MangoError::Invalid(_))
        ));
        let mut bad = request();
        bad.manifest_id = "../manifest".to_owned();
        assert!(matches!(
            validate_request(&bad),
            Err(MangoError::Invalid(_))
        ));
        let mut bad = request();
        bad.install_directory = PathBuf::from(r"E:\Launcher\cache\..\outside");
        assert!(matches!(
            validate_request(&bad),
            Err(MangoError::Invalid(_))
        ));
        let mut bad = request();
        bad.install_directory = PathBuf::from(r"relative\base");
        assert!(matches!(
            validate_request(&bad),
            Err(MangoError::Invalid(_))
        ));
        assert!(matches!(
            validate_request(&request()),
            Err(MangoError::Invalid(_))
        ));
    }

    #[test]
    fn accepts_an_existing_incomplete_install_directory_for_resume() {
        let root = tempfile::tempdir().unwrap();
        let node = root.path().join("node.exe");
        let worker = root.path().join("run-mango.js");
        let working = root.path().join("mango-work");
        let install = root.path().join("bases").join("230411-1");
        fs::write(&node, b"fixture").unwrap();
        fs::write(&worker, b"fixture").unwrap();
        fs::create_dir_all(&working).unwrap();
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("Warframe.x64.exe"), b"partial materialization").unwrap();
        let request = SteamBaseRequest {
            root_directory: root.path().to_owned(),
            node_executable: node,
            worker_entry: worker,
            working_directory: working,
            install_directory: install,
            depot_id: "230411".to_owned(),
            manifest_id: "1".to_owned(),
            log_file: root.path().join("Launcher/logs").join("mango-base.log"),
        };
        validate_request(&request).expect("existing target is resumable");
    }

    #[test]
    fn manifest_json_yields_unique_chunk_sizes_and_total_bytes() {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let json = format!(
            r#"{{"files":[{{"chunks":[{{"sha":"{sha_a}","cb_original":100}},{{"sha":"{sha_b}","cb_original":200}}]}},{{"chunks":[{{"sha":"{sha_a}","cb_original":100}}]}}]}}"#
        );
        let plan = MangoPlan::from_json(json.as_bytes()).expect("manifest plan");
        assert_eq!(plan.chunk_count(), 2);
        assert_eq!(plan.total_bytes, 300);
        assert_eq!(plan.sizes.get(&sha_a), Some(&100));
        assert!(MangoPlan::from_json(br#"{"files":[]}"#).is_none());
    }

    #[tokio::test]
    async fn validated_cached_manifest_skips_node_metadata_processes() {
        let root = tempfile::tempdir().unwrap();
        let working = root.path().join("mango-work");
        fs::create_dir_all(&working).unwrap();
        let request = SteamBaseRequest {
            root_directory: root.path().to_owned(),
            node_executable: root.path().join("missing-node.exe"),
            worker_entry: root.path().join("missing-worker.js"),
            working_directory: working.clone(),
            install_directory: root.path().join("bases").join("230411-1"),
            depot_id: "230411".to_owned(),
            manifest_id: "1".to_owned(),
            log_file: root.path().join("Launcher/logs").join("mango.log"),
        };
        let sha = "a".repeat(40);
        fs::write(
            manifest_json_path(&request),
            format!(r#"{{"files":[{{"chunks":[{{"sha":"{sha}","cb_original":100}}]}}]}}"#),
        )
        .unwrap();
        let log: SharedLog = Arc::new(Mutex::new(RotatingLog::open(&request.log_file).unwrap()));
        let plan = load_or_create_plan(&request, &log, None)
            .await
            .expect("cached plan is readable")
            .expect("valid cached manifest avoids spawning Node");
        assert_eq!(plan.chunk_count(), 1);
        assert_eq!(plan.total_bytes, 100);
    }

    #[test]
    fn parser_counts_only_unique_successful_chunks_and_reuses_cached_chunk_names() {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("depot").join("230411").join("chunk");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(&sha_a), b"cached").unwrap();
        let mut sizes = HashMap::new();
        sizes.insert(sha_a.clone(), 100_u64);
        sizes.insert(sha_b.clone(), 200_u64);
        let plan = MangoPlan {
            chunks: vec![
                SteamChunk {
                    sha: sha_a.clone(),
                    original_bytes: 100,
                    compressed_bytes: None,
                },
                SteamChunk {
                    sha: sha_b.clone(),
                    original_bytes: 200,
                    compressed_bytes: None,
                },
            ],
            sizes,
            total_bytes: 300,
        };
        assert!(has_cached_chunks(root.path(), "230411"));
        let mut tracker = MangoProgressTracker::new(Some(plan), root.path(), "230411");
        let initial = tracker.snapshot();
        assert_eq!(initial.phase, MangoProgressPhase::AcquiringBase);
        assert_eq!(initial.chunks_done, 1);
        assert_eq!(initial.chunks_total, Some(2));
        assert_eq!(initial.bytes_done, Some(100));
        assert_eq!(initial.bytes_total, Some(300));

        assert!(!tracker.observe_line(&format!(
            "depot/230411/chunk/{sha_b}: Downloading from https://cache1.steamcontent.com"
        )));
        assert!(!tracker.observe_line(&format!("depot/230411/chunk/{sha_b}: Got 503")));
        assert!(!tracker.observe_line(&format!("depot/230999/chunk/{sha_b}: Got 200")));
        assert!(tracker.observe_line("Verifying chunks..."));
        assert_eq!(tracker.snapshot().phase, MangoProgressPhase::VerifyingBase);
        assert!(tracker.observe_line(&format!("depot/230411/chunk/{sha_b}: Got 200")));
        let complete = tracker.snapshot();
        assert_eq!(complete.phase, MangoProgressPhase::AcquiringBase);
        assert_eq!(complete.chunks_done, 2);
        assert_eq!(complete.bytes_done, Some(300));
        assert_eq!(complete.bytes_total, Some(300));

        assert!(!tracker.observe_line(&format!("depot/230411/chunk/{sha_b}: Got 200")));
        assert!(!tracker.observe_line(&format!("depot/230411/chunk/{sha_a}: Got 200")));
        assert_eq!(tracker.snapshot().chunks_done, 2);
        assert!(tracker.observe_line("All chunks are downloaded. Finishing install..."));
        assert_eq!(tracker.snapshot().phase, MangoProgressPhase::UnpackingBase);
        assert!(!tracker.observe_line("All chunks are downloaded. Finishing install..."));
        assert!(!tracker.observe_line("Install finished."));
        assert_eq!(tracker.snapshot().phase, MangoProgressPhase::UnpackingBase);
    }

    #[test]
    fn node_thread_pool_size_uses_all_cores_and_caps_at_thirty_two() {
        assert_eq!(node_thread_pool_size(1), 1);
        assert_eq!(node_thread_pool_size(4), 4);
        assert_eq!(node_thread_pool_size(8), 8);
        assert_eq!(node_thread_pool_size(32), 32);
        assert_eq!(node_thread_pool_size(64), 32);
        assert_eq!(node_thread_pool_size(0), 1);
        let available = std::thread::available_parallelism().unwrap().get();
        assert_eq!(
            configured_node_thread_pool_size(),
            node_thread_pool_size(available)
        );
        assert!(configured_node_thread_pool_size() <= 32);
    }

    #[test]
    fn native_file_verification_maps_to_explicit_verifying_base_phase() {
        let assembling = UnpackProgress {
            chunks_done: 5,
            chunks_total: 10,
            bytes_done: 500,
            bytes_total: 1_000,
            verifying_files: false,
        };
        let assembling = mango_progress_from_native(&assembling);
        assert_eq!(assembling.phase, MangoProgressPhase::NativeUnpackingBase);
        assert_eq!(assembling.bytes_done, Some(500));
        assert_eq!(assembling.bytes_total, Some(1_000));

        let verifying = UnpackProgress {
            chunks_done: 10,
            chunks_total: 10,
            bytes_done: 1_000,
            bytes_total: 1_000,
            verifying_files: true,
        };
        let verifying = mango_progress_from_native(&verifying);
        assert_eq!(
            verifying.phase,
            MangoProgressPhase::VerifyingBase,
            "the post-unpack SHA-1 readback must use the processing-only UI phase"
        );
        assert_eq!(verifying.chunks_done, 10);
        assert_eq!(verifying.chunks_total, Some(10));
    }

    #[test]
    fn depot_key_cache_parser_requires_exactly_thirty_two_hex_bytes() {
        let text = format!("  {}\r\n", "aB".repeat(32));
        let key = decode_depot_key(&text).expect("valid 64-character depot key");
        assert_eq!(key, [0xab; 32]);
        assert!(decode_depot_key(&"a".repeat(63)).is_none());
        assert!(decode_depot_key(&"z".repeat(64)).is_none());
    }

    fn test_log(root: &std::path::Path) -> Arc<Mutex<RotatingLog>> {
        Arc::new(Mutex::new(
            RotatingLog::open(&root.join("mango.log")).expect("open test log"),
        ))
    }

    #[tokio::test]
    async fn normal_mango_fallback_happy_path_skips_verify_chunks() {
        let root = tempfile::tempdir().unwrap();
        let log = test_log(root.path());
        let mut calls = Vec::new();
        let outcome: Result<(), MangoError> = run_mango_fallback_with(
            |verify_first| {
                calls.push(if verify_first {
                    "verify-chunks"
                } else {
                    "download-and-install"
                });
                std::future::ready(Ok(()))
            },
            &log,
            None,
        )
        .await;
        outcome.expect("normal Mango materialization succeeds");
        assert_eq!(calls, vec!["download-and-install"]);
    }

    #[tokio::test]
    async fn mango_fallback_verifies_and_retries_once_only_after_chunk_failure() {
        let root = tempfile::tempdir().unwrap();
        let log = test_log(root.path());
        let mut calls = Vec::new();
        let outcome: Result<(), MangoError> = run_mango_fallback_with(
            |verify_first| {
                if verify_first {
                    calls.push("verify-chunks");
                    calls.push("download-and-install retry");
                    std::future::ready(Ok(()))
                } else {
                    calls.push("download-and-install");
                    std::future::ready(Err(MangoError::Exit {
                        status: "exit code: 1".to_owned(),
                        stderr_tail:
                            "Error: depot/230411/chunk/abc seems to have a problem: Hash mismatch"
                                .to_owned(),
                    }))
                }
            },
            &log,
            None,
        )
        .await;
        outcome.expect("the single verify/retry cycle recovers");
        assert_eq!(
            calls,
            vec![
                "download-and-install",
                "verify-chunks",
                "download-and-install retry"
            ]
        );

        let mut non_chunk_calls = Vec::new();
        let outcome: Result<(), MangoError> = run_mango_fallback_with(
            |verify_first| {
                non_chunk_calls.push(verify_first);
                std::future::ready(Err(MangoError::Exit {
                    status: "exit code: 1".to_owned(),
                    stderr_tail: "Error: connect ETIMEDOUT cache.steamcontent.com".to_owned(),
                }))
            },
            &log,
            None,
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(
            non_chunk_calls,
            vec![false],
            "non-chunk failures do not verify or retry"
        );
    }

    #[test]
    fn chunk_failure_classifier_is_specific_and_retries_once() {
        assert!(stderr_indicates_chunk_error(
            "Error: depot/230411/chunk/abc seems to have a problem: VZip: CRC check failed"
        ));
        assert!(stderr_indicates_chunk_error(
            "depot/230411/chunk/abc is missing"
        ));
        assert!(!stderr_indicates_chunk_error("Error: fetch failed"));
        let error = MangoError::Exit {
            status: "exit code: 1".to_owned(),
            stderr_tail: "depot/230411/chunk/abc seems to have a problem".to_owned(),
        };
        assert!(mango_verify_retry_needed(&error, false));
        assert!(!mango_verify_retry_needed(&error, true));
    }

    fn two_chunk_plan() -> MangoPlan {
        let sha_a = "a".repeat(40);
        let sha_b = "b".repeat(40);
        let mut sizes = HashMap::new();
        sizes.insert(sha_a.clone(), 400);
        sizes.insert(sha_b.clone(), 600);
        MangoPlan {
            chunks: vec![
                SteamChunk {
                    sha: sha_a,
                    original_bytes: 400,
                    compressed_bytes: Some(250),
                },
                SteamChunk {
                    sha: sha_b,
                    original_bytes: 600,
                    compressed_bytes: Some(350),
                },
            ],
            sizes,
            total_bytes: 1_000,
        }
    }

    #[test]
    fn enospc_stderr_becomes_structured_disk_space_failure_with_raw_detail() {
        let root = tempfile::tempdir().unwrap();
        let mut request = request();
        request.root_directory = root.path().to_owned();
        let raw = "Error: ENOSPC: no space left on device, write\n    at async write (node:internal/fs/promises:1582:8)\n    at async install (lib.js:261:6)\n  errno: -4055,\n  code: 'ENOSPC'";
        let error = classify_worker_output(
            &request,
            "exit code: 0xC0000409".to_owned(),
            raw.to_owned(),
            Some(115_000_000_000),
        );
        let MangoError::InsufficientDiskSpace(shortfall) = error else {
            panic!("ENOSPC must be translated, not shown as an opaque worker exit");
        };
        assert_eq!(shortfall.root_path, root.path());
        assert_eq!(shortfall.required_bytes, Some(115_000_000_000));
        assert!(shortfall.available_bytes.is_some());
        assert_eq!(shortfall.detail.as_deref(), Some(raw));
        let message = shortfall.message();
        assert!(message.contains("Not enough free disk space"));
        assert!(message.contains(&root.path().display().to_string()));
        assert!(message.contains("ENOSPC"));
        assert!(message.contains("Current free space"));
        assert!(message.contains("Already-downloaded chunks remain cached for Resume"));
        assert!(message.contains("GB"));
        assert!(!message.contains("0xC0000409"));
    }

    #[test]
    fn ordinary_worker_failure_keeps_status_and_raw_stderr_separate() {
        let request = request();
        let raw = "Error: unexpected response\n  code: 'EHOSTDOWN'".to_owned();
        let error = classify_worker_output(&request, "exit code: 1".to_owned(), raw.clone(), None);
        match error {
            MangoError::Exit {
                status,
                stderr_tail,
            } => {
                assert_eq!(status, "exit code: 1");
                assert_eq!(stderr_tail, raw);
            }
            other => panic!("unexpected classification: {other}"),
        }
    }

    #[tokio::test]
    async fn base_preflight_counts_only_remaining_chunks_plus_unpacked_base_and_headroom() {
        let root = tempfile::tempdir().unwrap();
        let mut request = request();
        request.root_directory = root.path().to_owned();
        request.working_directory = root.path().join("mango-work");
        let plan = two_chunk_plan();
        let fresh = base_acquisition_requirement(&request, &plan).await;
        assert_eq!(fresh, 250 + 350 + 1_000 + BASE_ACQUISITION_HEADROOM_BYTES);

        let cache = request
            .working_directory
            .join("depot")
            .join("230411")
            .join("chunk");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join(&plan.chunks[0].sha), b"cached raw chunk").unwrap();
        let resumed = base_acquisition_requirement(&request, &plan).await;
        assert_eq!(resumed, 350 + 1_000 + BASE_ACQUISITION_HEADROOM_BYTES);

        assert!(base_space_shortfall(&request, resumed, resumed).is_none());
        let shortfall = base_space_shortfall(&request, resumed, resumed - 1)
            .expect("one byte short must fail preflight");
        assert_eq!(shortfall.root_path, root.path());
        assert_eq!(shortfall.required_bytes, Some(resumed));
        assert_eq!(shortfall.available_bytes, Some(resumed - 1));
        let detail = shortfall
            .detail
            .as_deref()
            .expect("structured space figures");
        assert!(detail.contains("required="));
        assert!(detail.contains("available="));
        assert!(detail.contains("root="));
        assert!(shortfall.message().contains("remaining compressed chunks"));
        assert!(
            shortfall
                .message()
                .contains("Free space or change the launcher folder")
        );
    }

    #[test]
    fn raw_chunks_are_pruned_only_after_the_matching_base_is_sealed() {
        let root = tempfile::tempdir().unwrap();
        let working = root.path().join("Launcher/cache").join("mango-work");
        let base = root
            .path()
            .join("Launcher/cache")
            .join("bases")
            .join("230411-3355344869077358827");
        let chunk_dir = working.join("depot").join("230411").join("chunk");
        let other_depot = working.join("depot").join("230999").join("chunk");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&chunk_dir).unwrap();
        fs::create_dir_all(&other_depot).unwrap();
        fs::write(base.join("Warframe.x64.exe"), b"unpacked base").unwrap();
        fs::write(chunk_dir.join("a".repeat(40)), b"raw").unwrap();
        fs::write(other_depot.join("b".repeat(40)), b"other").unwrap();

        // Failed, paused or cancelled acquisition leaves an unsealed base.
        assert_eq!(
            prune_raw_chunks_after_base_completion(
                &base,
                &working,
                "230411",
                "3355344869077358827"
            )
            .unwrap(),
            ChunkPruneOutcome::BaseNotComplete
        );
        assert!(chunk_dir.join("a".repeat(40)).is_file());

        // A marker for another manifest cannot authorize this deletion.
        write_completion(&base, "230411", "111111111111111111").unwrap();
        assert_eq!(
            prune_raw_chunks_after_base_completion(
                &base,
                &working,
                "230411",
                "3355344869077358827"
            )
            .unwrap(),
            ChunkPruneOutcome::BaseNotComplete
        );
        assert!(chunk_dir.join("a".repeat(40)).is_file());

        write_completion(&base, "230411", "3355344869077358827").unwrap();
        assert_eq!(
            prune_raw_chunks_after_base_completion(
                &base,
                &working,
                "230411",
                "3355344869077358827"
            )
            .unwrap(),
            ChunkPruneOutcome::Removed
        );
        assert!(!chunk_dir.exists());
        assert!(base.join("Warframe.x64.exe").is_file());
        assert!(other_depot.join("b".repeat(40)).is_file());
        assert_eq!(
            prune_raw_chunks_after_base_completion(
                &base,
                &working,
                "230411",
                "3355344869077358827"
            )
            .unwrap(),
            ChunkPruneOutcome::Absent
        );
    }

    #[tokio::test]
    async fn stderr_tail_and_enospc_are_preserved_when_mango_log_writes_fail() {
        let root = tempfile::tempdir().unwrap();
        let log_path = root.path().join("mango.log");
        let mut initial = RotatingLog::with_limits(&log_path, 4, 1).unwrap();
        initial.write_bytes(b"full").unwrap();
        drop(initial);
        fs::create_dir(log_path.with_file_name("mango.log.1")).unwrap();
        let log = Arc::new(Mutex::new(
            RotatingLog::with_limits(&log_path, 4, 1).unwrap(),
        ));
        let tail: super::SharedStderrTail = Arc::new(Mutex::new(VecDeque::new()));
        let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
        let (mut writer, reader) = tokio::io::duplex(16);
        let pump = tokio::spawn(super::pump_lines(
            reader,
            log,
            sender,
            Some(Arc::clone(&tail)),
        ));
        let write_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            writer
                .write_all(b"first line\nError: ENOSPC no space left on device\nlast line\n")
                .await
                .unwrap();
            writer.shutdown().await.unwrap();
        });
        let pump_result = tokio::time::timeout(Duration::from_secs(2), pump)
            .await
            .expect("log failure must not stop stderr draining")
            .unwrap();
        assert!(
            pump_result.is_err(),
            "the log write failure is still reported"
        );
        tokio::time::timeout(Duration::from_secs(2), write_task)
            .await
            .expect("writer reaches EOF without EPIPE")
            .unwrap();
        let mut received = Vec::new();
        while let Ok(line) = lines.try_recv() {
            received.push(line);
        }
        assert_eq!(received.len(), 3);
        let tail_text = tail
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        assert!(tail_text.contains("ENOSPC"));
        assert!(tail_text.contains("last line"));
    }
}
