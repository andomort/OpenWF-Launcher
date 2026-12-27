//! One resumable HTTPS downloader for pinned tools, runtime packages and
//! catalog patch archives.
//!
//! Integrity is optional when the catalog only advertises a size: the acquired
//! bytes are hashed and returned for later inspection. Pinned inputs require a
//! matching SHA-256. A partial destination is retained on interruption and
//! resumed with an HTTP range request.

use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::cancel::CancelFlag;

const DEFAULT_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_BASE: Duration = Duration::from_millis(500);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);
const PARALLEL_RANGE_THRESHOLD: u64 = 16 * 1024 * 1024;
const PARALLEL_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const PARALLEL_WORKERS: usize = 6;
const PARALLEL_CHECKPOINT_SCHEMA: u32 = 1;
const PARALLEL_CHUNK_ATTEMPTS: u32 = 4;
const PARALLEL_CHUNK_RETRY_BASE: Duration = Duration::from_millis(150);
const PARALLEL_CHUNK_RETRY_MAX: Duration = Duration::from_secs(2);
const PARALLEL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const PARALLEL_CHECKPOINT_CHUNKS: usize = 8;
const PROGRESS_NOTIFICATION_INTERVAL: Duration = Duration::from_millis(100);

struct ThrottledProgress<'a, F> {
    callback: &'a mut F,
    last_sent: Option<Instant>,
    last_bytes: u64,
}

impl<'a, F: FnMut(DownloadProgress)> ThrottledProgress<'a, F> {
    fn new(callback: &'a mut F) -> Self {
        Self {
            callback,
            last_sent: None,
            last_bytes: 0,
        }
    }

    fn emit(&mut self, update: DownloadProgress) {
        let now = Instant::now();
        let first_received_bytes = self.last_bytes == 0 && update.bytes_done > 0;
        if first_received_bytes
            || self.last_sent.is_none_or(|last| {
                now.saturating_duration_since(last) >= PROGRESS_NOTIFICATION_INTERVAL
            })
        {
            (self.callback)(update);
            self.last_sent = Some(now);
        }
        self.last_bytes = update.bytes_done;
    }

    fn force(&mut self, update: DownloadProgress) {
        (self.callback)(update);
        self.last_sent = Some(Instant::now());
    }
}

#[derive(Debug, Clone, Copy)]
struct ParallelConfig {
    threshold_bytes: u64,
    chunk_size: u64,
    workers: usize,
}

const DEFAULT_PARALLEL_CONFIG: ParallelConfig = ParallelConfig {
    threshold_bytes: PARALLEL_RANGE_THRESHOLD,
    chunk_size: PARALLEL_CHUNK_SIZE,
    workers: PARALLEL_WORKERS,
};

#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub url: String,
    /// Must be absolute and already inside the launcher's controlled storage.
    pub destination: PathBuf,
    pub expected_size: Option<u64>,
    /// Optional pin. When absent, the returned SHA-256 describes the acquired
    /// bytes and callers must validate the artifact before using it.
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    /// Bytes retained from a prior partial file; zero starts from scratch.
    pub resumed_from: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSummary {
    pub url: String,
    pub destination: PathBuf,
    pub bytes: u64,
    pub resumed_from: u64,
    pub downloaded_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct DownloadError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl DownloadError {
    fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == "download_cancelled"
    }
}

impl fmt::Display for DownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DownloadError {}

fn cancelled(partial: bool) -> DownloadError {
    DownloadError::new(
        "download_cancelled",
        if partial {
            "Download paused; the partial file was kept for resume."
        } else {
            "Download cancelled before any new bytes were written."
        },
        true,
    )
}

fn io_error(message: impl Into<String>) -> DownloadError {
    DownloadError::new("download_io", message, false)
}

pub(crate) fn absolute_windows_path(path: &Path) -> bool {
    if path.to_str().is_none_or(|text| text.contains('\0')) {
        return false;
    }
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    let supported_prefix = matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    );
    if !supported_prefix || !matches!(components.next(), Some(Component::RootDir)) {
        return false;
    }
    !components.any(|component| matches!(component, Component::ParentDir))
}

fn validate_request(
    request: &DownloadRequest,
) -> Result<(String, Option<u64>, Option<String>), DownloadError> {
    let url = Url::parse(&request.url).map_err(|error| {
        DownloadError::new("download_url_invalid", format!("URL: {error}"), false)
    })?;
    let loopback_http_trial =
        cfg!(debug_assertions) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (url.scheme() != "https" && !loopback_http_trial) || url.host_str().is_none() {
        return Err(DownloadError::new(
            "download_url_invalid",
            "downloads require an absolute HTTPS URL (HTTP is allowed only for a 127.0.0.1 debug trial)",
            false,
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(DownloadError::new(
            "download_url_invalid",
            "download URLs must not contain embedded credentials",
            false,
        ));
    }
    if !absolute_windows_path(&request.destination) {
        return Err(DownloadError::new(
            "download_request_invalid",
            "destination must be an absolute Windows path without parent traversal",
            false,
        ));
    }
    if request.expected_size == Some(0) {
        return Err(DownloadError::new(
            "download_request_invalid",
            "expected archive size must be positive when supplied",
            false,
        ));
    }
    let expected_sha256 = match &request.expected_sha256 {
        Some(expected) => {
            let expected = expected.trim().to_ascii_lowercase();
            if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(DownloadError::new(
                    "download_request_invalid",
                    "expected SHA-256 must have 64 hexadecimal characters when supplied",
                    false,
                ));
            }
            Some(expected)
        }
        None => None,
    };
    Ok((url.to_string(), request.expected_size, expected_sha256))
}

/// Exclusive share-mode lock. The tiny lock file may remain after a crash; the
/// OS releases its handle, so the next resume attempt can open it again.
pub(crate) struct DownloadLock {
    _file: File,
}

impl DownloadLock {
    pub(crate) fn acquire(destination: &Path) -> Result<Self, DownloadError> {
        let filename = destination
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                DownloadError::new(
                    "download_request_invalid",
                    "destination filename is invalid",
                    false,
                )
            })?;
        let lock_path = destination.with_file_name(format!("{filename}.lock"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(0)
            .open(&lock_path)
            .map_err(|error| {
                let sharing_violation = matches!(error.raw_os_error(), Some(32 | 33));
                if sharing_violation {
                    DownloadError::new(
                        "download_lock_busy",
                        "another download already owns this destination",
                        false,
                    )
                } else if error.kind() == std::io::ErrorKind::PermissionDenied {
                    io_error(format!(
                        "open download lock {}: access denied ({error})",
                        lock_path.display()
                    ))
                } else {
                    io_error(format!("open download lock: {error}"))
                }
            })?;
        Ok(Self { _file: file })
    }
}

fn hash_prefix_blocking(path: &Path, length: u64) -> Result<Sha256, DownloadError> {
    crate::file_ops::sha256_file_prefix_hasher(path, length)
        .map_err(|error| io_error(format!("hash partial file: {error}")))
}

async fn hash_prefix(path: PathBuf, length: u64) -> Result<Sha256, DownloadError> {
    tokio::task::spawn_blocking(move || hash_prefix_blocking(&path, length))
        .await
        .map_err(|error| io_error(format!("partial-file hashing task failed: {error}")))?
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, rest) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn parse_unsatisfied_total(value: &str) -> Option<u64> {
    let (unit, rest) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    rest.trim().strip_prefix("*/")?.trim().parse::<u64>().ok()
}

fn response_content_length(response: &reqwest::Response) -> Result<Option<u64>, DownloadError> {
    let Some(value) = response.headers().get(CONTENT_LENGTH) else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| {
        DownloadError::new(
            "download_response_invalid",
            "server sent an invalid Content-Length header",
            false,
        )
    })?;
    let length = text.trim().parse::<u64>().map_err(|_| {
        DownloadError::new(
            "download_response_invalid",
            format!("server sent an invalid Content-Length value: {text}"),
            false,
        )
    })?;
    Ok(Some(length))
}

fn hex_digest(hasher: Sha256) -> String {
    format!("{:x}", hasher.finalize())
}

fn digest_mismatch(expected: &str, actual: &str) -> DownloadError {
    DownloadError::new(
        "download_digest_mismatch",
        format!(
            "SHA-256 mismatch: expected {expected}, got {actual}; incomplete/bad file retained for diagnosis"
        ),
        false,
    )
}

fn http_error(status: StatusCode) -> DownloadError {
    let retryable = matches!(
        status,
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error();
    DownloadError::new(
        "download_http",
        format!("server answered HTTP {}", status.as_u16()),
        retryable,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeProbe {
    Supported { total_bytes: u64 },
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompletedRange {
    /// Inclusive first byte of a completed fixed-size chunk.
    start: u64,
    /// Inclusive last byte of a completed fixed-size chunk.
    end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RangeCheckpoint {
    schema_version: u32,
    source_url: String,
    total_bytes: u64,
    chunk_size: u64,
    completed_ranges: Vec<CompletedRange>,
}

struct CheckpointBatchPolicy {
    dirty: bool,
    completed_since_save: usize,
    last_saved: Instant,
}

impl CheckpointBatchPolicy {
    fn new(now: Instant) -> Self {
        Self {
            dirty: false,
            completed_since_save: 0,
            last_saved: now,
        }
    }

    fn record_completed(&mut self) {
        self.dirty = true;
        self.completed_since_save = self.completed_since_save.saturating_add(1);
    }

    fn should_save(&self, now: Instant) -> bool {
        self.dirty
            && (self.completed_since_save >= PARALLEL_CHECKPOINT_CHUNKS
                || now.saturating_duration_since(self.last_saved) >= PARALLEL_CHECKPOINT_INTERVAL)
    }

    fn mark_saved(&mut self, now: Instant) {
        self.dirty = false;
        self.completed_since_save = 0;
        self.last_saved = now;
    }
}

enum ParallelAttempt {
    Completed(DownloadSummary),
    FallbackToSingle,
}

enum ParallelEvent {
    Bytes(u64),
    ChunkCompleted { index: usize },
    Failed(DownloadError),
    Fallback,
}

enum ChunkFailure {
    Fallback,
    Download(DownloadError),
}

fn parallel_part_path(destination: &Path) -> Result<PathBuf, DownloadError> {
    let filename = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            DownloadError::new(
                "download_request_invalid",
                "destination filename is invalid",
                false,
            )
        })?;
    Ok(destination.with_file_name(format!("{filename}.part")))
}

fn parallel_checkpoint_path(destination: &Path) -> Result<PathBuf, DownloadError> {
    let filename = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            DownloadError::new(
                "download_request_invalid",
                "destination filename is invalid",
                false,
            )
        })?;
    Ok(destination.with_file_name(format!("{filename}.parts.json")))
}

fn parallel_checkpoint_temporary(checkpoint: &Path) -> Result<PathBuf, DownloadError> {
    let filename = checkpoint
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            DownloadError::new(
                "download_request_invalid",
                "checkpoint filename is invalid",
                false,
            )
        })?;
    Ok(checkpoint.with_file_name(format!("{filename}.tmp")))
}

async fn wait_for_cancel(cancel: Option<&CancelFlag>) {
    match cancel {
        Some(flag) => flag.requested().await,
        None => std::future::pending::<()>().await,
    }
}

async fn send_request(
    builder: reqwest::RequestBuilder,
    cancel: Option<&CancelFlag>,
) -> Result<reqwest::Response, DownloadError> {
    let sent = if let Some(flag) = cancel {
        tokio::select! {
            biased;
            () = flag.requested() => return Err(cancelled(false)),
            result = builder.send() => result,
        }
    } else {
        builder.send().await
    };
    sent.map_err(|error| {
        DownloadError::new(
            "download_network",
            format!("Could not reach the artifact server: {error}"),
            true,
        )
    })
}

fn accepts_byte_ranges(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("bytes"))
        })
}

async fn probe_range_support(
    client: &reqwest::Client,
    url: &str,
    expected_size: Option<u64>,
    config: ParallelConfig,
    cancel: Option<&CancelFlag>,
) -> Result<RangeProbe, DownloadError> {
    let head = send_request(client.head(url), cancel).await;
    if let Ok(response) = head
        && response.status().is_success()
        && let Some(length) = response_content_length(&response)?
    {
        if length < config.threshold_bytes || !accepts_byte_ranges(&response) {
            return Ok(RangeProbe::Unsupported);
        }
        if let Some(expected) = expected_size
            && length != expected
        {
            return Err(DownloadError::new(
                "download_size_invalid",
                format!("server content length is {length}, expected {expected}"),
                false,
            ));
        }
        return Ok(RangeProbe::Supported {
            total_bytes: length,
        });
    }

    // A range-ignorant server may answer a one-byte probe with 200 and a full
    // body. Dropping that response closes the stream before a large transfer
    // begins, and the caller falls back to the original single-stream path.
    let response = send_request(client.get(url).header(RANGE, "bytes=0-0"), cancel).await?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let header = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    DownloadError::new(
                        "download_response_invalid",
                        "range probe did not include Content-Range",
                        false,
                    )
                })?;
            let (start, end, total) = parse_content_range(header).ok_or_else(|| {
                DownloadError::new(
                    "download_response_invalid",
                    format!("range probe contained an invalid Content-Range: {header}"),
                    false,
                )
            })?;
            let total = total.ok_or_else(|| {
                DownloadError::new(
                    "download_response_invalid",
                    "range probe did not report the complete representation size",
                    false,
                )
            })?;
            if start != 0 || end != 0 {
                return Err(DownloadError::new(
                    "download_response_invalid",
                    format!("range probe answered bytes {start}-{end} instead of 0-0"),
                    false,
                ));
            }
            if let Some(expected) = expected_size
                && total != expected
            {
                return Err(DownloadError::new(
                    "download_size_invalid",
                    format!("server content length is {total}, expected {expected}"),
                    false,
                ));
            }
            if total < config.threshold_bytes {
                Ok(RangeProbe::Unsupported)
            } else {
                Ok(RangeProbe::Supported { total_bytes: total })
            }
        }
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => Ok(RangeProbe::Unsupported),
        status => Err(http_error(status)),
    }
}

fn checkpoint_from_completed(
    url: &str,
    total_bytes: u64,
    chunk_size: u64,
    completed: &[bool],
) -> RangeCheckpoint {
    let mut completed_ranges = Vec::new();
    let mut index = 0;
    while index < completed.len() {
        if !completed[index] {
            index += 1;
            continue;
        }
        let first = index;
        while index + 1 < completed.len() && completed[index + 1] {
            index += 1;
        }
        let start = first as u64 * chunk_size;
        let end = ((index as u64 + 1) * chunk_size)
            .min(total_bytes)
            .saturating_sub(1);
        completed_ranges.push(CompletedRange { start, end });
        index += 1;
    }
    RangeCheckpoint {
        schema_version: PARALLEL_CHECKPOINT_SCHEMA,
        source_url: url.to_owned(),
        total_bytes,
        chunk_size,
        completed_ranges,
    }
}

fn save_checkpoint(path: &Path, checkpoint: &RangeCheckpoint) -> Result<(), DownloadError> {
    let temporary = parallel_checkpoint_temporary(path)?;
    let mut bytes = serde_json::to_vec(checkpoint)
        .map_err(|error| io_error(format!("serialize range checkpoint: {error}")))?;
    bytes.push(b'\n');
    let mut file = File::create(&temporary)
        .map_err(|error| io_error(format!("create range checkpoint: {error}")))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| io_error(format!("write range checkpoint: {error}")))?;
    drop(file);
    fs::rename(&temporary, path)
        .map_err(|error| io_error(format!("commit range checkpoint: {error}")))
}

fn remove_generated_file(path: &Path) -> Result<(), DownloadError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(format!(
            "remove generated download file {}: {error}",
            path.display()
        ))),
    }
}

fn reset_parallel_state(
    part_path: &Path,
    checkpoint_path: &Path,
    temporary_path: &Path,
    total_bytes: u64,
) -> Result<(), DownloadError> {
    remove_generated_file(part_path)?;
    remove_generated_file(checkpoint_path)?;
    remove_generated_file(temporary_path)?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)
        .map_err(|error| io_error(format!("create preallocated range file: {error}")))?;
    file.set_len(total_bytes)
        .map_err(|error| io_error(format!("preallocate range file: {error}")))
}

fn prepare_parallel_checkpoint(
    part_path: &Path,
    checkpoint_path: &Path,
    temporary_path: &Path,
    url: &str,
    total_bytes: u64,
    config: ParallelConfig,
) -> Result<(Vec<bool>, u64), DownloadError> {
    let chunk_count = usize::try_from(total_bytes.div_ceil(config.chunk_size)).map_err(|_| {
        DownloadError::new(
            "download_size_invalid",
            "artifact size cannot be represented by the range checkpoint",
            false,
        )
    })?;
    if checkpoint_path.is_file() {
        let bytes = fs::read(checkpoint_path)
            .map_err(|error| io_error(format!("read range checkpoint: {error}")))?;
        // A truncated, malformed, or stale checkpoint is disposable local
        // state. Discard it and restart the part file cleanly instead of
        // blocking every future resume with a non-retryable state error.
        if let Ok(checkpoint) = serde_json::from_slice::<RangeCheckpoint>(&bytes) {
            let state_matches = checkpoint.schema_version == PARALLEL_CHECKPOINT_SCHEMA
                && checkpoint.source_url == url
                && checkpoint.total_bytes == total_bytes
                && checkpoint.chunk_size == config.chunk_size;
            let part_matches = fs::metadata(part_path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == total_bytes);
            if state_matches && part_matches {
                let mut completed = vec![false; chunk_count];
                let mut valid = true;
                for range in checkpoint.completed_ranges {
                    if range.start > range.end || range.end >= total_bytes {
                        valid = false;
                        break;
                    }
                    for (index, done) in completed.iter_mut().enumerate() {
                        let chunk_start = index as u64 * config.chunk_size;
                        let chunk_end = ((index as u64 + 1) * config.chunk_size)
                            .min(total_bytes)
                            .saturating_sub(1);
                        if range.start <= chunk_start && range.end >= chunk_end {
                            *done = true;
                        }
                    }
                }
                if valid {
                    let completed_bytes = completed
                        .iter()
                        .enumerate()
                        .filter(|(_, done)| **done)
                        .map(|(index, _)| chunk_size_at(index, total_bytes, config.chunk_size))
                        .sum();
                    return Ok((completed, completed_bytes));
                }
            }
        }
    }

    reset_parallel_state(part_path, checkpoint_path, temporary_path, total_bytes)?;
    let completed = vec![false; chunk_count];
    let checkpoint = checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
    save_checkpoint(checkpoint_path, &checkpoint)?;
    Ok((completed, 0))
}

fn chunk_size_at(index: usize, total_bytes: u64, chunk_size: u64) -> u64 {
    let start = index as u64 * chunk_size;
    (total_bytes - start.min(total_bytes)).min(chunk_size)
}

struct ParallelWorker {
    client: reqwest::Client,
    url: String,
    part_path: PathBuf,
    total_bytes: u64,
    config: ParallelConfig,
    queue: Arc<std::sync::Mutex<VecDeque<usize>>>,
    events: mpsc::UnboundedSender<ParallelEvent>,
    cancel: Option<CancelFlag>,
}

impl ParallelWorker {
    async fn run(self) {
        let mut file = match tokio::fs::OpenOptions::new()
            .write(true)
            .open(&self.part_path)
            .await
        {
            Ok(file) => file,
            Err(error) => {
                let _ = self.events.send(ParallelEvent::Failed(io_error(format!(
                    "open preallocated range file: {error}"
                ))));
                return;
            }
        };
        loop {
            let next = self
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pop_front();
            let Some(index) = next else {
                break;
            };
            match self.fetch_chunk(&mut file, index, &self.events).await {
                Ok(()) => {
                    if self
                        .events
                        .send(ParallelEvent::ChunkCompleted { index })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(ChunkFailure::Fallback) => {
                    let _ = self.events.send(ParallelEvent::Fallback);
                    break;
                }
                Err(ChunkFailure::Download(error)) => {
                    let _ = self.events.send(ParallelEvent::Failed(error));
                    break;
                }
            }
        }
    }

    async fn fetch_chunk(
        &self,
        file: &mut tokio::fs::File,
        index: usize,
        events: &mpsc::UnboundedSender<ParallelEvent>,
    ) -> Result<(), ChunkFailure> {
        let mut attempt = 1_u32;
        loop {
            match self.fetch_chunk_once(file, index, events).await {
                Ok(()) => return Ok(()),
                Err(ChunkFailure::Download(error))
                    if error.retryable
                        && !error.is_cancelled()
                        && attempt < PARALLEL_CHUNK_ATTEMPTS =>
                {
                    let exponent = (attempt - 1).min(4);
                    let delay = PARALLEL_CHUNK_RETRY_BASE
                        .saturating_mul(1_u32 << exponent)
                        .min(PARALLEL_CHUNK_RETRY_MAX);
                    wait_for_retry(self.cancel.as_ref(), delay)
                        .await
                        .map_err(|_| ChunkFailure::Download(cancelled(true)))?;
                    attempt += 1;
                }
                Err(other) => return Err(other),
            }
        }
    }

    async fn fetch_chunk_once(
        &self,
        file: &mut tokio::fs::File,
        index: usize,
        events: &mpsc::UnboundedSender<ParallelEvent>,
    ) -> Result<(), ChunkFailure> {
        let start = index as u64 * self.config.chunk_size;
        let end = ((index as u64 + 1) * self.config.chunk_size)
            .min(self.total_bytes)
            .saturating_sub(1);
        let expected_length = end - start + 1;
        let mut response = send_request(
            self.client
                .get(&self.url)
                .header(RANGE, format!("bytes={start}-{end}")),
            self.cancel.as_ref(),
        )
        .await
        .map_err(ChunkFailure::Download)?;
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {}
            StatusCode::OK => return Err(ChunkFailure::Fallback),
            status => return Err(ChunkFailure::Download(http_error(status))),
        }
        let range_text = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                ChunkFailure::Download(DownloadError::new(
                    "download_response_invalid",
                    "206 response did not include Content-Range",
                    false,
                ))
            })?;
        let (answer_start, answer_end, total) =
            parse_content_range(range_text).ok_or_else(|| {
                ChunkFailure::Download(DownloadError::new(
                    "download_response_invalid",
                    format!("206 response contained an invalid Content-Range: {range_text}"),
                    false,
                ))
            })?;
        if answer_start != start || answer_end != end || total != Some(self.total_bytes) {
            return Err(ChunkFailure::Download(DownloadError::new(
                "download_response_invalid",
                format!(
                    "range worker requested bytes {start}-{end}/{}, but server answered {range_text}",
                    self.total_bytes
                ),
                false,
            )));
        }
        if let Some(length) = response_content_length(&response).map_err(ChunkFailure::Download)?
            && length != expected_length
        {
            return Err(ChunkFailure::Download(DownloadError::new(
                "download_response_invalid",
                format!(
                    "206 Content-Length is {length}, but requested range covers {expected_length} bytes"
                ),
                false,
            )));
        }
        file.seek(SeekFrom::Start(start)).await.map_err(|error| {
            ChunkFailure::Download(io_error(format!("seek range output: {error}")))
        })?;
        let mut received = 0_u64;
        loop {
            let next = if let Some(flag) = self.cancel.as_ref() {
                tokio::select! {
                    biased;
                    () = flag.requested() => {
                        return Err(ChunkFailure::Download(cancelled(true)));
                    }
                    next = response.chunk() => next,
                }
            } else {
                response.chunk().await
            };
            let Some(chunk) = next.map_err(|error| {
                ChunkFailure::Download(DownloadError::new(
                    "download_network",
                    format!(
                        "range worker was interrupted after {received} of {expected_length} bytes: {error}"
                    ),
                    true,
                ))
            })?
            else {
                break;
            };
            let next_received = received.saturating_add(chunk.len() as u64);
            if next_received > expected_length {
                return Err(ChunkFailure::Download(DownloadError::new(
                    "download_response_invalid",
                    format!("server sent more than the requested {expected_length} bytes"),
                    false,
                )));
            }
            file.write_all(&chunk).await.map_err(|error| {
                ChunkFailure::Download(io_error(format!("write range output: {error}")))
            })?;
            received = next_received;
        }
        file.flush().await.map_err(|error| {
            ChunkFailure::Download(io_error(format!("flush range output: {error}")))
        })?;
        if received != expected_length {
            return Err(ChunkFailure::Download(DownloadError::new(
                "download_network",
                format!("range worker received {received} bytes, expected {expected_length}"),
                true,
            )));
        }
        // Report bytes only after the chunk attempt is complete so a failed
        // attempt followed by a per-chunk retry cannot double-count progress.
        if events.send(ParallelEvent::Bytes(expected_length)).is_err() {
            return Err(ChunkFailure::Download(cancelled(true)));
        }
        Ok(())
    }
}

async fn abort_workers(workers: &mut JoinSet<()>) {
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

#[allow(clippy::too_many_arguments)]
async fn download_parallel_once<F>(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
    config: ParallelConfig,
) -> Result<ParallelAttempt, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(false));
    }
    let RangeProbe::Supported { total_bytes } =
        probe_range_support(client, url, expected_size, config, cancel).await?
    else {
        return Ok(ParallelAttempt::FallbackToSingle);
    };
    let part_path = parallel_part_path(destination)?;
    let checkpoint_path = parallel_checkpoint_path(destination)?;
    let temporary_path = parallel_checkpoint_temporary(&checkpoint_path)?;
    let (mut completed, mut completed_bytes) = prepare_parallel_checkpoint(
        &part_path,
        &checkpoint_path,
        &temporary_path,
        url,
        total_bytes,
        config,
    )?;
    let mut checkpoint_policy = CheckpointBatchPolicy::new(Instant::now());
    let resumed_from = completed_bytes;
    progress(DownloadProgress {
        bytes_done: resumed_from,
        bytes_total: Some(total_bytes),
        resumed_from,
    });
    let remaining: VecDeque<usize> = completed
        .iter()
        .enumerate()
        .filter(|(_, done)| !**done)
        .map(|(index, _)| index)
        .collect();
    if !remaining.is_empty() {
        let mut workers = JoinSet::new();
        let queue = Arc::new(std::sync::Mutex::new(remaining));
        let (events, mut receiver) = mpsc::unbounded_channel();
        let worker_count = config.workers.max(1).min(queue.lock().unwrap().len());
        for _ in 0..worker_count {
            workers.spawn(
                ParallelWorker {
                    client: client.clone(),
                    url: url.to_owned(),
                    part_path: part_path.clone(),
                    total_bytes,
                    config,
                    queue: queue.clone(),
                    events: events.clone(),
                    cancel: cancel.cloned(),
                }
                .run(),
            );
        }
        drop(events);
        let mut checkpoint_tick = tokio::time::interval(PARALLEL_CHECKPOINT_INTERVAL);
        checkpoint_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut bytes_done = completed_bytes;
        loop {
            tokio::select! {
                biased;
                () = wait_for_cancel(cancel) => {
                    // Workers observe the same cooperative flag at their next
                    // network read. Let them finish syncing any chunk whose
                    // bytes were already fully received, then persist those
                    // completed ranges before returning the paused error.
                    while let Some(event) = receiver.recv().await {
                        match event {
                            ParallelEvent::Bytes(delta) => {
                                bytes_done = bytes_done.saturating_add(delta);
                            }
                            ParallelEvent::ChunkCompleted { index } if !completed[index] => {
                                completed[index] = true;
                            }
                            _ => {}
                        }
                    }
                    while workers.join_next().await.is_some() {}
                    let checkpoint = checkpoint_from_completed(
                        url,
                        total_bytes,
                        config.chunk_size,
                        &completed,
                    );
                    save_checkpoint(&checkpoint_path, &checkpoint)?;
                    return Err(cancelled(bytes_done > 0));
                }
                _ = checkpoint_tick.tick() => {
                    let now = Instant::now();
                    if checkpoint_policy.should_save(now) {
                        let checkpoint = checkpoint_from_completed(
                            url,
                            total_bytes,
                            config.chunk_size,
                            &completed,
                        );
                        save_checkpoint(&checkpoint_path, &checkpoint)?;
                        checkpoint_policy.mark_saved(now);
                    }
                }
                event = receiver.recv() => {
                    let Some(first) = event else { break; };
                    let mut batch = Vec::with_capacity(64);
                    batch.push(first);
                    while batch.len() < 256 {
                        match receiver.try_recv() {
                            Ok(event) => batch.push(event),
                            Err(_) => break,
                        }
                    }
                    let mut progress_changed = false;
                    let mut checkpoint_changed = false;
                    let mut new_completions = 0_usize;
                    let mut failure = None;
                    let mut fallback = false;
                    for event in batch {
                        match event {
                            ParallelEvent::Bytes(delta) => {
                                bytes_done = bytes_done.saturating_add(delta);
                                progress_changed = true;
                            }
                            ParallelEvent::ChunkCompleted { index } if !completed[index] => {
                                completed[index] = true;
                                completed_bytes = completed_bytes
                                    .saturating_add(chunk_size_at(index, total_bytes, config.chunk_size));
                                checkpoint_changed = true;
                                new_completions += 1;
                            }
                            ParallelEvent::Failed(error) => failure = Some(error),
                            ParallelEvent::Fallback => fallback = true,
                            _ => {}
                        }
                    }
                    for _ in 0..new_completions {
                        checkpoint_policy.record_completed();
                    }
                    if checkpoint_policy.should_save(Instant::now()) {
                        let checkpoint = checkpoint_from_completed(
                            url,
                            total_bytes,
                            config.chunk_size,
                            &completed,
                        );
                        save_checkpoint(&checkpoint_path, &checkpoint)?;
                        checkpoint_policy.mark_saved(Instant::now());
                    }
                    if progress_changed || checkpoint_changed {
                        progress(DownloadProgress {
                            bytes_done: bytes_done.max(completed_bytes).min(total_bytes),
                            bytes_total: Some(total_bytes),
                            resumed_from,
                        });
                    }
                    if let Some(error) = failure {
                        if error.code == "download_cancelled" {
                            // The biased select above will drain remaining
                            // workers and checkpoint their completed chunks.
                            continue;
                        }
                        abort_workers(&mut workers).await;
                        while let Ok(event) = receiver.try_recv() {
                            match event {
                                ParallelEvent::Bytes(delta) => {
                                    bytes_done = bytes_done.saturating_add(delta);
                                }
                                ParallelEvent::ChunkCompleted { index }
                                    if !completed[index] =>
                                {
                                    completed[index] = true;
                                    completed_bytes = completed_bytes.saturating_add(
                                        chunk_size_at(index, total_bytes, config.chunk_size),
                                    );
                                }
                                _ => {}
                            }
                        }
                        // Always persist the last completed set on failure.
                        let checkpoint = checkpoint_from_completed(
                            url,
                            total_bytes,
                            config.chunk_size,
                            &completed,
                        );
                        save_checkpoint(&checkpoint_path, &checkpoint)?;
                        return Err(error);
                    }
                    if cancel.is_some_and(CancelFlag::is_requested) {
                        continue;
                    }
                    if fallback {
                        abort_workers(&mut workers).await;
                        let checkpoint = checkpoint_from_completed(
                            url,
                            total_bytes,
                            config.chunk_size,
                            &completed,
                        );
                        save_checkpoint(&checkpoint_path, &checkpoint)?;
                        return Ok(ParallelAttempt::FallbackToSingle);
                    }
                }
            }
        }
        while let Some(joined) = workers.join_next().await {
            if let Err(error) = joined {
                let checkpoint =
                    checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
                let _ = save_checkpoint(&checkpoint_path, &checkpoint);
                return Err(DownloadError::new(
                    "download_worker_failed",
                    format!("range worker stopped unexpectedly: {error}"),
                    true,
                ));
            }
        }
    }
    if completed.iter().any(|done| !done) {
        let checkpoint = checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
        let _ = save_checkpoint(&checkpoint_path, &checkpoint);
        return Err(DownloadError::new(
            "download_response_invalid",
            "range workers ended before every chunk was completed",
            true,
        ));
    }
    if fs::metadata(&part_path)
        .map_err(|error| io_error(format!("inspect range output: {error}")))?
        .len()
        != total_bytes
    {
        let checkpoint = checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
        let _ = save_checkpoint(&checkpoint_path, &checkpoint);
        return Err(DownloadError::new(
            "download_size_invalid",
            format!("assembled range file is not exactly {total_bytes} bytes"),
            false,
        ));
    }
    // Parallel workers wrote disjoint ranges through buffered handles. Flush
    // their bytes to the part file once here instead of syncing every 4 MiB
    // chunk, and only publish the destination after this durability point.
    let part_file = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part_path)
        .await
    {
        Ok(file) => file,
        Err(error) => {
            let checkpoint =
                checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
            let _ = save_checkpoint(&checkpoint_path, &checkpoint);
            return Err(io_error(format!(
                "open assembled range file for sync: {error}"
            )));
        }
    };
    if let Err(error) = part_file.sync_data().await {
        let checkpoint = checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
        let _ = save_checkpoint(&checkpoint_path, &checkpoint);
        return Err(io_error(format!(
            "sync assembled range file before commit: {error}"
        )));
    }
    drop(part_file);
    let checkpoint = checkpoint_from_completed(url, total_bytes, config.chunk_size, &completed);
    save_checkpoint(&checkpoint_path, &checkpoint)?;
    checkpoint_policy.mark_saved(Instant::now());
    let actual = hex_digest(hash_prefix(part_path.clone(), total_bytes).await?);
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(true));
    }
    if let Some(expected) = expected_sha256
        && actual != expected
    {
        return Err(digest_mismatch(expected, &actual));
    }
    if destination.exists() {
        return Err(DownloadError::new(
            "download_request_invalid",
            "destination appeared while range download was completing",
            false,
        ));
    }
    fs::rename(&part_path, destination)
        .map_err(|error| io_error(format!("commit assembled range file: {error}")))?;
    remove_generated_file(&checkpoint_path)?;
    remove_generated_file(&temporary_path)?;
    progress(DownloadProgress {
        bytes_done: total_bytes,
        bytes_total: Some(total_bytes),
        resumed_from,
    });
    Ok(ParallelAttempt::Completed(DownloadSummary {
        url: url.to_owned(),
        destination: destination.to_owned(),
        bytes: total_bytes,
        resumed_from,
        downloaded_bytes: total_bytes.saturating_sub(resumed_from),
        sha256: actual,
    }))
}

fn remove_parallel_temporary_files(destination: &Path) -> Result<(), DownloadError> {
    let part = parallel_part_path(destination)?;
    let checkpoint = parallel_checkpoint_path(destination)?;
    let temporary = parallel_checkpoint_temporary(&checkpoint)?;
    remove_generated_file(&part)?;
    remove_generated_file(&checkpoint)?;
    remove_generated_file(&temporary)
}

/// Download with three attempts and exponential backoff on transient network,
/// throttling and server failures. Digest, range and request failures are not
/// retried. The exclusive destination lock spans the attempts and backoff.
pub async fn download<F>(
    request: &DownloadRequest,
    cancel: Option<&CancelFlag>,
    progress: F,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    download_with_policy(
        request,
        cancel,
        progress,
        DEFAULT_ATTEMPTS,
        DEFAULT_RETRY_BASE,
    )
    .await
}

/// Download through the shared HTTPS pipeline while requiring the initial URL
/// and every redirect to remain on a host accepted by `allowed_host`. The
/// callback is also responsible for requiring HTTPS; `validate_request` still
/// enforces the downloader's normal absolute-HTTPS request rules.
pub async fn download_with_host_allowlist<F, P>(
    request: &DownloadRequest,
    cancel: Option<&CancelFlag>,
    progress: F,
    allowed_host: P,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
    P: Fn(&Url) -> bool + Send + Sync + 'static,
{
    validate_request(request)?;
    let parsed = Url::parse(&request.url).map_err(|error| {
        DownloadError::new("download_url_invalid", format!("URL: {error}"), false)
    })?;
    if !allowed_host(&parsed) {
        return Err(DownloadError::new(
            "download_url_invalid",
            "download URL is outside the allowed host list",
            false,
        ));
    }
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if let Err(reason) = validate_download_redirect_url(attempt.url()) {
            return attempt.error(reason);
        }
        if !allowed_host(attempt.url()) {
            return attempt.error("download redirect left an allowed HTTPS host");
        }
        attempt.follow()
    });
    let client = build_download_client(Some(redirect_policy))?;
    download_with_parallel_policy_and_client(
        request,
        cancel,
        progress,
        DEFAULT_ATTEMPTS,
        DEFAULT_RETRY_BASE,
        DEFAULT_PARALLEL_CONFIG,
        &client,
    )
    .await
}

async fn wait_for_retry(cancel: Option<&CancelFlag>, delay: Duration) -> Result<(), DownloadError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(false));
    }
    if let Some(flag) = cancel {
        tokio::select! {
            biased;
            () = flag.requested() => Err(cancelled(false)),
            () = tokio::time::sleep(delay) => Ok(()),
        }
    } else {
        tokio::time::sleep(delay).await;
        Ok(())
    }
}

fn validate_download_redirect_url(url: &Url) -> Result<(), &'static str> {
    let loopback_http_trial =
        cfg!(debug_assertions) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (url.scheme() != "https" && !loopback_http_trial) || url.host_str().is_none() {
        return Err(
            "download redirect must remain an absolute HTTPS URL (HTTP is allowed only for a 127.0.0.1 debug trial)",
        );
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("download redirect must not contain embedded credentials");
    }
    Ok(())
}

fn default_download_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if let Err(reason) = validate_download_redirect_url(attempt.url()) {
            return attempt.error(reason);
        }
        attempt.follow()
    })
}

fn build_download_client(
    redirect_policy: Option<reqwest::redirect::Policy>,
) -> Result<reqwest::Client, DownloadError> {
    let builder = reqwest::Client::builder()
        .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
        // Update checks run before Play. Keep an unreachable endpoint from
        // stalling launch while still allowing large archives to transfer.
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(10))
        .redirect(redirect_policy.unwrap_or_else(default_download_redirect_policy));
    builder.build().map_err(|error| {
        DownloadError::new(
            "download_network",
            format!("initialize downloader: {error}"),
            true,
        )
    })
}

fn shared_download_client() -> Result<&'static reqwest::Client, DownloadError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = build_download_client(None)?;
    // Another thread may win initialization; both clients have identical
    // configuration and the winning pooled client is reused.
    let _ = CLIENT.set(built);
    CLIENT.get().ok_or_else(|| {
        DownloadError::new(
            "download_network",
            "initialize downloader: shared client was unavailable",
            true,
        )
    })
}

async fn download_with_policy<F>(
    request: &DownloadRequest,
    cancel: Option<&CancelFlag>,
    progress: F,
    max_attempts: u32,
    retry_base: Duration,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    download_with_parallel_policy(
        request,
        cancel,
        progress,
        max_attempts,
        retry_base,
        DEFAULT_PARALLEL_CONFIG,
    )
    .await
}

async fn download_with_parallel_policy<F>(
    request: &DownloadRequest,
    cancel: Option<&CancelFlag>,
    progress: F,
    max_attempts: u32,
    retry_base: Duration,
    parallel_config: ParallelConfig,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    let client = shared_download_client()?;
    download_with_parallel_policy_and_client(
        request,
        cancel,
        progress,
        max_attempts,
        retry_base,
        parallel_config,
        client,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_with_parallel_policy_and_client<F>(
    request: &DownloadRequest,
    cancel: Option<&CancelFlag>,
    mut progress: F,
    max_attempts: u32,
    retry_base: Duration,
    parallel_config: ParallelConfig,
    client: &reqwest::Client,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(false));
    }
    let (url, expected_size, expected_sha256) = validate_request(request)?;
    if let Some(parent) = request.destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| io_error(format!("create destination directory: {error}")))?;
    }
    let _lock = DownloadLock::acquire(&request.destination)?;
    let attempts = max_attempts.max(1);
    let existing = match fs::metadata(&request.destination) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => {
            return Err(DownloadError::new(
                "download_request_invalid",
                "destination exists but is not a regular file",
                false,
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(io_error(format!("inspect destination: {error}"))),
    };
    if let Some(expected) = expected_size
        && existing > expected
    {
        return Err(DownloadError::new(
            "download_size_invalid",
            format!("existing file is larger than expected ({existing} > {expected})"),
            false,
        ));
    }
    let try_parallel = existing == 0
        && expected_size.is_none_or(|expected| expected >= parallel_config.threshold_bytes);
    if try_parallel {
        if request.destination.exists() {
            remove_generated_file(&request.destination)?;
        }
        for attempt in 1..=attempts {
            match download_parallel_once(
                client,
                &url,
                &request.destination,
                expected_size,
                expected_sha256.as_deref(),
                cancel,
                &mut progress,
                parallel_config,
            )
            .await
            {
                Ok(ParallelAttempt::Completed(summary)) => return Ok(summary),
                Ok(ParallelAttempt::FallbackToSingle) => {
                    remove_parallel_temporary_files(&request.destination)?;
                    break;
                }
                Err(error) if error.retryable && !error.is_cancelled() && attempt < attempts => {
                    let exponent = (attempt - 1).min(4);
                    let delay = retry_base
                        .saturating_mul(1_u32 << exponent)
                        .min(MAX_RETRY_DELAY);
                    wait_for_retry(cancel, delay).await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    for attempt in 1..=attempts {
        match download_once(
            client,
            &url,
            &request.destination,
            expected_size,
            expected_sha256.as_deref(),
            cancel,
            &mut progress,
        )
        .await
        {
            Ok(summary) => return Ok(summary),
            Err(error) if error.retryable && !error.is_cancelled() && attempt < attempts => {
                let exponent = (attempt - 1).min(4);
                let delay = retry_base
                    .saturating_mul(1_u32 << exponent)
                    .min(MAX_RETRY_DELAY);
                wait_for_retry(cancel, delay).await?;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("at least one download attempt is made")
}

#[allow(clippy::too_many_arguments)]
async fn download_once<F>(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
) -> Result<DownloadSummary, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(false));
    }
    let mut progress = ThrottledProgress::new(progress);
    let existing = match fs::metadata(destination) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => {
            return Err(DownloadError::new(
                "download_request_invalid",
                "destination exists but is not a regular file",
                false,
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(io_error(format!("inspect destination: {error}"))),
    };
    if let Some(expected) = expected_size
        && existing > expected
    {
        return Err(DownloadError::new(
            "download_size_invalid",
            format!("existing file is larger than expected ({existing} > {expected})"),
            false,
        ));
    }
    if expected_size == Some(existing) {
        progress.emit(DownloadProgress {
            bytes_done: existing,
            bytes_total: Some(existing),
            resumed_from: existing,
        });
        let hasher = hash_prefix(destination.to_owned(), existing).await?;
        if cancel.is_some_and(CancelFlag::is_requested) {
            return Err(cancelled(false));
        }
        let actual = hex_digest(hasher);
        if let Some(expected) = expected_sha256
            && actual != expected
        {
            return Err(digest_mismatch(expected, &actual));
        }
        return Ok(DownloadSummary {
            url: url.to_owned(),
            destination: destination.to_owned(),
            bytes: existing,
            resumed_from: existing,
            downloaded_bytes: 0,
            sha256: actual,
        });
    }
    if existing > 0 {
        progress.emit(DownloadProgress {
            bytes_done: existing,
            bytes_total: expected_size,
            resumed_from: existing,
        });
    }
    let mut builder = client.get(url);
    if existing > 0 {
        builder = builder.header(RANGE, format!("bytes={existing}-"));
    }
    let sent = if let Some(flag) = cancel {
        tokio::select! {
            biased;
            () = flag.requested() => return Err(cancelled(existing > 0)),
            result = builder.send() => result,
        }
    } else {
        builder.send().await
    };
    let mut response = sent.map_err(|error| {
        DownloadError::new(
            "download_network",
            format!("Could not reach the artifact server: {error}"),
            true,
        )
    })?;
    let status = response.status();
    if existing > 0 && status == StatusCode::RANGE_NOT_SATISFIABLE {
        let header = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok());
        let total = header.and_then(parse_unsatisfied_total);
        if total != Some(existing) || expected_size.is_some_and(|expected| expected != existing) {
            return Err(DownloadError::new(
                "download_response_invalid",
                format!("server rejected resume at byte {existing} with an invalid Content-Range"),
                false,
            ));
        }
        let hasher = hash_prefix(destination.to_owned(), existing).await?;
        if cancel.is_some_and(CancelFlag::is_requested) {
            return Err(cancelled(false));
        }
        let actual = hex_digest(hasher);
        if let Some(expected) = expected_sha256
            && actual != expected
        {
            return Err(digest_mismatch(expected, &actual));
        }
        progress.emit(DownloadProgress {
            bytes_done: existing,
            bytes_total: Some(existing),
            resumed_from: existing,
        });
        return Ok(DownloadSummary {
            url: url.to_owned(),
            destination: destination.to_owned(),
            bytes: existing,
            resumed_from: existing,
            downloaded_bytes: 0,
            sha256: actual,
        });
    }
    if !status.is_success() {
        return Err(http_error(status));
    }

    let (append, resumed_from, total_from_response) = if status == StatusCode::PARTIAL_CONTENT {
        if existing == 0 {
            return Err(DownloadError::new(
                "download_response_invalid",
                "server returned 206 for a fresh download",
                false,
            ));
        }
        let range_header = response.headers().get(CONTENT_RANGE).ok_or_else(|| {
            DownloadError::new(
                "download_response_invalid",
                "206 response did not include Content-Range",
                false,
            )
        })?;
        let range_text = range_header.to_str().map_err(|_| {
            DownloadError::new(
                "download_response_invalid",
                "206 response contained a non-text Content-Range header",
                false,
            )
        })?;
        let (start, end, total) = parse_content_range(range_text).ok_or_else(|| {
            DownloadError::new(
                "download_response_invalid",
                format!("206 response contained an invalid Content-Range: {range_text}"),
                false,
            )
        })?;
        if start != existing {
            return Err(DownloadError::new(
                "download_response_invalid",
                format!(
                    "server resumed at byte {start}, but the retained partial file ends at byte {existing}"
                ),
                false,
            ));
        }
        let total = total.ok_or_else(|| {
            DownloadError::new(
                "download_response_invalid",
                "206 Content-Range did not provide the complete representation size",
                false,
            )
        })?;
        if end.checked_add(1) != Some(total) {
            return Err(DownloadError::new(
                "download_response_invalid",
                format!("206 Content-Range ended at {end} before the complete size {total}"),
                false,
            ));
        }
        if let Some(expected) = expected_size
            && total != expected
        {
            return Err(DownloadError::new(
                "download_size_invalid",
                format!("resumed representation is {total} bytes, expected {expected}"),
                false,
            ));
        }
        if let Some(length) = response_content_length(&response)?
            && length != end - start + 1
        {
            return Err(DownloadError::new(
                "download_response_invalid",
                format!(
                    "206 Content-Length is {length}, but Content-Range covers {} bytes",
                    end - start + 1
                ),
                false,
            ));
        }
        (true, existing, Some(total))
    } else if status == StatusCode::OK {
        let length = response_content_length(&response)?;
        if let Some(expected) = expected_size
            && let Some(length) = length
            && length != expected
        {
            return Err(DownloadError::new(
                "download_size_invalid",
                format!("server content length is {length}, expected {expected}"),
                false,
            ));
        }
        let total = expected_size.or(length);
        if existing > 0 {
            // The server ignored Range and sent the complete object. The old
            // partial bytes are truncated when the output file is opened.
            progress.emit(DownloadProgress {
                bytes_done: 0,
                bytes_total: total,
                resumed_from: 0,
            });
        }
        (false, 0, total)
    } else {
        return Err(DownloadError::new(
            "download_response_invalid",
            format!("unsupported successful HTTP status {status}"),
            false,
        ));
    };
    let total = expected_size.or(total_from_response);
    progress.emit(DownloadProgress {
        bytes_done: resumed_from,
        bytes_total: total,
        resumed_from,
    });
    let mut hasher = if append {
        hash_prefix(destination.to_owned(), resumed_from).await?
    } else {
        Sha256::new()
    };
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled(resumed_from > 0));
    }
    let mut output = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(destination)
        .await
        .map_err(|error| io_error(format!("open destination: {error}")))?;
    let mut downloaded_bytes = 0_u64;
    loop {
        let next = if let Some(flag) = cancel {
            tokio::select! {
                biased;
                () = flag.requested() => return Err(cancelled(true)),
                next = response.chunk() => next,
            }
        } else {
            response.chunk().await
        };
        let Some(chunk) = next.map_err(|error| {
            DownloadError::new(
                "download_network",
                format!("download was interrupted after {downloaded_bytes} new bytes: {error}"),
                true,
            )
        })?
        else {
            break;
        };
        let next_bytes = resumed_from
            .saturating_add(downloaded_bytes)
            .saturating_add(chunk.len() as u64);
        if let Some(expected) = expected_size
            && next_bytes > expected
        {
            return Err(DownloadError::new(
                "download_size_invalid",
                format!("server sent more than the expected {expected} bytes"),
                false,
            ));
        }
        output
            .write_all(&chunk)
            .await
            .map_err(|error| io_error(format!("write destination: {error}")))?;
        hasher.update(&chunk);
        downloaded_bytes += chunk.len() as u64;
        progress.emit(DownloadProgress {
            bytes_done: resumed_from.saturating_add(downloaded_bytes),
            bytes_total: total,
            resumed_from,
        });
    }
    output
        .flush()
        .await
        .map_err(|error| io_error(format!("flush destination: {error}")))?;
    output
        .sync_all()
        .await
        .map_err(|error| io_error(format!("sync destination: {error}")))?;
    let bytes = resumed_from.saturating_add(downloaded_bytes);
    let expected_total = expected_size.or(total_from_response);
    if let Some(expected) = expected_total
        && bytes != expected
    {
        return Err(DownloadError::new(
            "download_size_invalid",
            format!("received {bytes} bytes, expected {expected}"),
            false,
        ));
    }
    progress.force(DownloadProgress {
        bytes_done: bytes,
        bytes_total: expected_total.or(total_from_response).or(Some(bytes)),
        resumed_from,
    });
    let actual = hex_digest(hasher);
    if let Some(expected) = expected_sha256
        && actual != expected
    {
        return Err(digest_mismatch(expected, &actual));
    }
    Ok(DownloadSummary {
        url: url.to_owned(),
        destination: destination.to_owned(),
        bytes,
        resumed_from,
        downloaded_bytes,
        sha256: actual,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    fn read_request(stream: &mut TcpStream) -> String {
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

    #[test]
    fn default_redirect_policy_rejects_https_to_http_downgrade_and_url_credentials() {
        let https = Url::parse("https://example.com/archive.7z").unwrap();
        assert!(validate_download_redirect_url(&https).is_ok());
        let downgrade = Url::parse("http://example.com/archive.7z").unwrap();
        let error = validate_download_redirect_url(&downgrade)
            .expect_err("HTTPS to HTTP downgrade must be rejected");
        assert!(error.contains("HTTPS"), "{error}");
        let credentials = Url::parse("https://user:secret@example.com/archive.7z").unwrap();
        let error = validate_download_redirect_url(&credentials)
            .expect_err("URL credentials must be rejected on redirect");
        assert!(error.contains("credentials"), "{error}");
        let _policy = default_download_redirect_policy();
    }

    #[test]
    fn download_request_rejects_url_credentials() {
        let request = DownloadRequest {
            url: "https://user:secret@example.com/archive.7z".to_owned(),
            destination: PathBuf::from(r"C:\OpenWFTest\archive.7z"),
            expected_size: None,
            expected_sha256: None,
        };
        let error = validate_request(&request).expect_err("URL credentials are refused");
        assert_eq!(error.code, "download_url_invalid");
        assert!(error.message.contains("credentials"));
    }

    fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &[u8]) {
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn serve<F>(connections: usize, handler: F) -> (String, JoinHandle<()>)
    where
        F: Fn(usize, TcpStream, String) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let handle = thread::spawn(move || {
            for index in 0..connections {
                let (mut stream, _) = listener.accept().expect("accept test request");
                let request = read_request(&mut stream);
                handler(index, stream, request);
            }
        });
        (format!("http://{address}/artifact"), handle)
    }

    fn request(
        url: &str,
        destination: &Path,
        size: Option<u64>,
        sha: Option<&str>,
    ) -> DownloadRequest {
        DownloadRequest {
            url: url.to_owned(),
            destination: destination.to_owned(),
            expected_size: size,
            expected_sha256: sha.map(str::to_owned),
        }
    }

    #[test]
    fn only_https_absolute_paths_and_valid_pins_are_accepted() {
        let base = request(
            "https://archive.org/download/example/file.7z",
            Path::new(r"E:\Launcher\cache\patch\file.7z"),
            Some(123),
            Some(&"a".repeat(64)),
        );
        assert!(validate_request(&base).is_ok());
        for destination in [
            r"\\fileserver\OpenWF\cache\file.7z",
            r"\\?\E:\Launcher\cache\file.7z",
            r"\\?\UNC\fileserver\OpenWF\cache\file.7z",
        ] {
            let mut absolute = base.clone();
            absolute.destination = PathBuf::from(destination);
            assert!(
                validate_request(&absolute).is_ok(),
                "valid UNC/verbatim destination was rejected: {destination}"
            );
        }

        let mut plain = base.clone();
        plain.url = "http://archive.org/file".to_owned();
        assert_eq!(
            validate_request(&plain).unwrap_err().code,
            "download_url_invalid"
        );
        let mut relative = base.clone();
        relative.destination = PathBuf::from(r"Launcher\cache\file.7z");
        assert_eq!(
            validate_request(&relative).unwrap_err().code,
            "download_request_invalid"
        );
        let mut traversal = base.clone();
        traversal.destination = PathBuf::from(r"E:\Launcher\cache\..\file.7z");
        assert_eq!(
            validate_request(&traversal).unwrap_err().code,
            "download_request_invalid"
        );
        let mut unpinned = base.clone();
        unpinned.expected_sha256 = Some("not-a-digest".to_owned());
        assert_eq!(
            validate_request(&unpinned).unwrap_err().code,
            "download_request_invalid"
        );
        let mut zero = base;
        zero.expected_size = Some(0);
        assert_eq!(
            validate_request(&zero).unwrap_err().code,
            "download_request_invalid"
        );
    }

    #[tokio::test]
    async fn rejects_non_https_source_before_creating_any_file() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("not-created.7z");
        let error = download(
            &request("http://example.invalid/file.7z", &destination, None, None),
            None,
            |_| {},
        )
        .await
        .expect_err("plain HTTP must be rejected");
        assert_eq!(error.code, "download_url_invalid");
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn rejects_existing_partial_larger_than_advertised_size() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("oversized.7z");
        fs::write(&destination, b"12345").unwrap();
        let error = download(
            &request(
                "https://example.invalid/file.7z",
                &destination,
                Some(4),
                None,
            ),
            None,
            |_| {},
        )
        .await
        .expect_err("oversized partial must fail before network");
        assert_eq!(error.code, "download_size_invalid");
        assert_eq!(fs::read(&destination).unwrap(), b"12345");
    }

    #[tokio::test]
    async fn cancellation_before_network_leaves_no_artifact() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("cancelled.7z");
        let cancel = CancelFlag::new();
        cancel.request();
        let error = download(
            &request(
                "https://example.invalid/file.7z",
                &destination,
                Some(4096),
                None,
            ),
            Some(&cancel),
            |_| {},
        )
        .await
        .expect_err("pre-cancelled acquisition");
        assert_eq!(error.code, "download_cancelled");
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn another_destination_owner_blocks_acquisition_before_network() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("contended.7z");
        let held = DownloadLock::acquire(&destination).expect("hold destination lock");
        let error = download(
            &request(
                "https://example.invalid/file.7z",
                &destination,
                Some(4096),
                None,
            ),
            None,
            |_| {},
        )
        .await
        .expect_err("contended destination");
        assert_eq!(error.code, "download_lock_busy");
        assert!(!destination.exists());
        drop(held);
    }

    #[tokio::test]
    async fn fresh_download_without_a_pin_reports_live_progress_and_sha256() {
        let body = b"hello downloader".to_vec();
        let expected_sha = sha256_hex(&body);
        let server_body = body.clone();
        let (url, server) = serve(2, move |_index, mut stream, request| {
            let length = server_body.len().to_string();
            if request.starts_with("HEAD ") {
                respond(&mut stream, "200 OK", &[("Content-Length", length)], &[]);
            } else {
                respond(
                    &mut stream,
                    "200 OK",
                    &[("Content-Length", length)],
                    &server_body,
                );
            }
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("fresh.bin");
        let events = Arc::new(Mutex::new(Vec::new()));
        let collect = events.clone();
        let summary = download(
            &request(&url, &destination, None, None),
            None,
            move |progress| collect.lock().unwrap().push(progress),
        )
        .await
        .expect("fresh download");
        server.join().expect("server thread");
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(summary.bytes, body.len() as u64);
        assert_eq!(summary.downloaded_bytes, body.len() as u64);
        assert_eq!(summary.resumed_from, 0);
        assert_eq!(summary.sha256, expected_sha);
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| {
            event.bytes_done == body.len() as u64 && event.bytes_total == Some(body.len() as u64)
        }));
    }

    #[tokio::test]
    async fn verified_content_range_resumes_an_existing_partial() {
        let full = b"hello world".to_vec();
        let expected_sha = sha256_hex(&full);
        let body = full[5..].to_vec();
        let (url, server) = serve(1, move |_index, mut stream, request| {
            let request = request.to_ascii_lowercase();
            assert!(request.contains("range: bytes=5-"), "{request}");
            let response_body = body.clone();
            respond(
                &mut stream,
                "206 Partial Content",
                &[
                    ("Content-Range", "bytes 5-10/11".to_owned()),
                    ("Content-Length", response_body.len().to_string()),
                ],
                &response_body,
            );
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("resume.bin");
        fs::write(&destination, &full[..5]).unwrap();
        let summary = download(
            &request(
                &url,
                &destination,
                Some(full.len() as u64),
                Some(&expected_sha),
            ),
            None,
            |_| {},
        )
        .await
        .expect("resumed download");
        server.join().expect("server thread");
        assert_eq!(fs::read(&destination).unwrap(), full);
        assert_eq!(summary.resumed_from, 5);
        assert_eq!(summary.downloaded_bytes, 6);
        assert_eq!(summary.bytes, 11);
        assert_eq!(summary.sha256, expected_sha);
    }

    #[tokio::test]
    async fn mismatched_content_range_is_rejected_without_changing_the_partial() {
        let (url, server) = serve(1, move |_index, mut stream, _request| {
            respond(
                &mut stream,
                "206 Partial Content",
                &[
                    ("Content-Range", "bytes 4-10/11".to_owned()),
                    ("Content-Length", "7".to_owned()),
                ],
                b" world!",
            );
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("wrong-range.bin");
        fs::write(&destination, b"hello").unwrap();
        let error = download(&request(&url, &destination, Some(11), None), None, |_| {})
            .await
            .expect_err("wrong range");
        server.join().expect("server thread");
        assert_eq!(error.code, "download_response_invalid");
        assert_eq!(fs::read(&destination).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn transient_server_errors_are_retried_with_backoff() {
        let body = b"eventually complete".to_vec();
        let server_body = body.clone();
        let (url, server) = serve(2, move |index, mut stream, _request| {
            if index == 0 {
                respond(&mut stream, "503 Service Unavailable", &[], b"");
            } else {
                let response_body = server_body.clone();
                respond(
                    &mut stream,
                    "200 OK",
                    &[("Content-Length", response_body.len().to_string())],
                    &response_body,
                );
            }
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("retry.bin");
        let summary = download_with_policy(
            &request(
                &url,
                &destination,
                Some(body.len() as u64),
                Some(&sha256_hex(&body)),
            ),
            None,
            |_| {},
            3,
            Duration::from_millis(1),
        )
        .await
        .expect("retry succeeds");
        server.join().expect("server thread");
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert_eq!(summary.downloaded_bytes, body.len() as u64);
    }

    #[tokio::test]
    async fn digest_mismatch_is_not_retried_and_retains_the_file() {
        let (url, server) = serve(1, move |_index, mut stream, _request| {
            respond(
                &mut stream,
                "200 OK",
                &[("Content-Length", "3".to_owned())],
                b"abc",
            );
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("bad-digest.bin");
        let error = download(
            &request(&url, &destination, Some(3), Some(&"0".repeat(64))),
            None,
            |_| {},
        )
        .await
        .expect_err("digest mismatch");
        server.join().expect("server thread");
        assert_eq!(error.code, "download_digest_mismatch");
        assert!(!error.retryable);
        assert_eq!(fs::read(&destination).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn cancellation_during_a_stalled_body_read_is_prompt_and_preserves_partial() {
        let (release, hold) = mpsc::channel::<()>();
        let (url, server) = serve(1, move |_index, mut stream, _request| {
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&vec![b'x'; 4096]);
            let _ = stream.flush();
            let _ = hold.recv_timeout(Duration::from_secs(5));
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("stalled.bin");
        let cancel = CancelFlag::new();
        let cancel_for_progress = cancel.clone();
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            download(
                &request(&url, &destination, Some(1_048_576), None),
                Some(&cancel),
                move |progress| {
                    if progress.bytes_done > 0 {
                        cancel_for_progress.request();
                    }
                },
            ),
        )
        .await
        .expect("stalled read must not block cancellation")
        .expect_err("cancelled download");
        let elapsed = started.elapsed();
        let _ = release.send(());
        server.join().expect("server thread");
        assert_eq!(result.code, "download_cancelled");
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
        let retained = fs::metadata(&destination)
            .expect("partial file retained")
            .len();
        assert_eq!(retained, 4096);
        assert!(
            result.message.contains("partial file was kept"),
            "cancellation message must survive the retry policy: {}",
            result.message
        );
    }

    struct ConcurrentServer {
        url: String,
        stop: Arc<std::sync::atomic::AtomicBool>,
        accept: Option<JoinHandle<()>>,
        connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Drop for ConcurrentServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(accept) = self.accept.take() {
                let _ = accept.join();
            }
            let handles: Vec<_> = {
                let mut connections = self.connections.lock().unwrap();
                std::mem::take(&mut *connections)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn serve_concurrent<F>(handler: F) -> ConcurrentServer
    where
        F: Fn(TcpStream, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind concurrent test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("concurrent test address");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<dyn Fn(TcpStream, String) + Send + Sync> = Arc::new(handler);
        let accept_stop = stop.clone();
        let accept_connections = connections.clone();
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        let connections = accept_connections.clone();
                        let connection = thread::spawn(move || {
                            let mut stream = stream;
                            let _ = stream.set_nonblocking(false);
                            let request = read_request(&mut stream);
                            // Hyper can open a spare pooled connection before
                            // assigning a request. It is not an HTTP request.
                            if !request.is_empty() {
                                handler(stream, request);
                            }
                        });
                        connections.lock().unwrap().push(connection);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        ConcurrentServer {
            url: format!("http://{address}/artifact"),
            stop,
            accept: Some(accept),
            connections,
        }
    }

    fn requested_range(request: &str) -> Option<(u64, u64)> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            let range = value.trim().strip_prefix("bytes=")?;
            let (start, end) = range.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()?))
        })
    }

    fn respond_range(stream: &mut TcpStream, body: &[u8], start: u64, end: u64) {
        let total = body.len() as u64;
        let slice = &body[start as usize..=end as usize];
        respond(
            stream,
            "206 Partial Content",
            &[
                ("Accept-Ranges", "bytes".to_owned()),
                ("Content-Length", slice.len().to_string()),
                ("Content-Range", format!("bytes {start}-{end}/{total}")),
            ],
            slice,
        );
    }

    #[test]
    fn corrupt_range_checkpoint_is_discarded_and_reset_for_a_clean_retry() {
        let root = tempfile::tempdir().unwrap();
        let part = root.path().join("retry.bin.part");
        let checkpoint = root.path().join("retry.bin.parts.json");
        let temporary = parallel_checkpoint_temporary(&checkpoint).unwrap();
        let config = ParallelConfig {
            threshold_bytes: 16,
            chunk_size: 16,
            workers: 1,
        };
        fs::write(&part, vec![b'o'; 32]).unwrap();
        fs::write(&checkpoint, b"{not valid json").unwrap();
        fs::write(&temporary, b"stale temporary checkpoint").unwrap();

        let (completed, done) = prepare_parallel_checkpoint(
            &part,
            &checkpoint,
            &temporary,
            "https://example.test/artifact.bin",
            32,
            config,
        )
        .expect("a corrupt checkpoint must self-heal instead of failing the download");
        assert_eq!(completed, vec![false, false]);
        assert_eq!(done, 0);
        assert_eq!(fs::metadata(&part).unwrap().len(), 32);
        assert!(!temporary.exists());
        let parsed: RangeCheckpoint =
            serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        assert!(parsed.completed_ranges.is_empty());

        let invalid_checkpoint = RangeCheckpoint {
            schema_version: PARALLEL_CHECKPOINT_SCHEMA,
            source_url: "https://example.test/artifact.bin".to_owned(),
            total_bytes: 32,
            chunk_size: 16,
            completed_ranges: vec![CompletedRange { start: 0, end: 99 }],
        };
        fs::write(
            &checkpoint,
            serde_json::to_vec(&invalid_checkpoint).unwrap(),
        )
        .unwrap();
        let (completed, done) = prepare_parallel_checkpoint(
            &part,
            &checkpoint,
            &temporary,
            "https://example.test/artifact.bin",
            32,
            config,
        )
        .unwrap();
        assert_eq!(completed, vec![false, false]);
        assert_eq!(done, 0);
    }

    #[test]
    fn batched_checkpoint_policy_persists_and_resumes_completed_ranges() {
        let start = Instant::now();
        let mut policy = CheckpointBatchPolicy::new(start);
        for _ in 0..PARALLEL_CHECKPOINT_CHUNKS - 1 {
            policy.record_completed();
            assert!(!policy.should_save(start + Duration::from_millis(50)));
        }
        policy.record_completed();
        assert!(policy.should_save(start + Duration::from_millis(50)));
        policy.mark_saved(start + Duration::from_millis(50));
        assert!(!policy.should_save(start + PARALLEL_CHECKPOINT_INTERVAL * 2));

        policy.record_completed();
        assert!(!policy.should_save(start + Duration::from_millis(75)));
        assert!(
            policy.should_save(start + Duration::from_millis(50) + PARALLEL_CHECKPOINT_INTERVAL)
        );

        let root = tempfile::tempdir().unwrap();
        let part = root.path().join("batched.bin.part");
        let checkpoint_path = root.path().join("batched.bin.parts.json");
        let temporary = parallel_checkpoint_temporary(&checkpoint_path).unwrap();
        let config = ParallelConfig {
            threshold_bytes: 16,
            chunk_size: 16,
            workers: 1,
        };
        let total = 12 * 16_u64;
        fs::write(&part, vec![0_u8; total as usize]).unwrap();
        let mut completed = vec![true; 12];
        completed[8..].fill(false);
        let checkpoint = checkpoint_from_completed(
            "https://example.test/batched.bin",
            total,
            config.chunk_size,
            &completed,
        );
        save_checkpoint(&checkpoint_path, &checkpoint).unwrap();
        let (resumed, bytes) = prepare_parallel_checkpoint(
            &part,
            &checkpoint_path,
            &temporary,
            "https://example.test/batched.bin",
            total,
            config,
        )
        .expect("the batched checkpoint is reusable for resume");
        assert_eq!(resumed, completed);
        assert_eq!(bytes, 8 * 16);
    }

    #[tokio::test]
    async fn transient_chunk_failure_retries_inside_worker_before_whole_file_retry() {
        let config = ParallelConfig {
            threshold_bytes: 16,
            chunk_size: 16,
            workers: 1,
        };
        let body: Arc<Vec<u8>> = Arc::new((0_u8..32).collect());
        let expected_sha = sha256_hex(&body);
        let range_requests = Arc::new(AtomicUsize::new(0));
        let server_requests = range_requests.clone();
        let server_body = body.clone();
        let server = serve_concurrent(move |mut stream, request| {
            if request.starts_with("HEAD ") {
                respond(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", "32".to_owned()),
                    ],
                    &[],
                );
                return;
            }
            let (start, end) = requested_range(&request).expect("range request");
            let ordinal = server_requests.fetch_add(1, Ordering::SeqCst);
            if ordinal == 0 {
                respond(&mut stream, "503 Service Unavailable", &[], b"retry");
                return;
            }
            respond_range(&mut stream, &server_body, start, end);
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("retried-chunk.bin");
        let summary = tokio::time::timeout(
            Duration::from_secs(5),
            download_with_parallel_policy(
                &request(&server.url, &destination, Some(32), Some(&expected_sha)),
                None,
                |_| {},
                1,
                Duration::from_millis(1),
                config,
            ),
        )
        .await
        .expect("per-chunk retry must finish promptly")
        .expect("per-chunk transient retry recovers without a whole-file retry");
        drop(server);
        assert_eq!(fs::read(&destination).unwrap(), *body);
        assert_eq!(summary.downloaded_bytes, 32);
        assert_eq!(
            range_requests.load(Ordering::SeqCst),
            3,
            "first chunk is retried once, second chunk succeeds on its first attempt"
        );
    }

    #[test]
    fn production_range_policy_uses_six_workers_four_mib_chunks_and_a_sixteen_mib_threshold() {
        assert_eq!(PARALLEL_WORKERS, 6);
        assert_eq!(PARALLEL_CHUNK_SIZE, 4 * 1024 * 1024);
        assert_eq!(PARALLEL_RANGE_THRESHOLD, 16 * 1024 * 1024);
    }

    #[tokio::test]
    async fn parallel_range_workers_assemble_byte_identical_verified_large_file() {
        let total = 24 * 1024 * 1024_u64;
        let body: Arc<Vec<u8>> = Arc::new(
            (0..total)
                .map(|index| (index.wrapping_mul(31).wrapping_add(7) % 251) as u8)
                .collect(),
        );
        let expected_sha = sha256_hex(&body);
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let server_body = body.clone();
        let server_ranges = ranges.clone();
        let server_gate = gate.clone();
        let server = serve_concurrent(move |mut stream, request| {
            if request.starts_with("HEAD ") {
                respond(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", total.to_string()),
                    ],
                    &[],
                );
                return;
            }
            let (start, end) = requested_range(&request)
                .unwrap_or_else(|| panic!("every worker sends a byte range: {request:?}"));
            server_ranges.lock().unwrap().push((start, end));
            let (lock, ready) = &*server_gate;
            let mut active = lock.lock().unwrap();
            *active += 1;
            ready.notify_all();
            while *active < 6 {
                let (next, timeout) = ready.wait_timeout(active, Duration::from_secs(5)).unwrap();
                active = next;
                if timeout.timed_out() {
                    break;
                }
            }
            drop(active);
            respond_range(&mut stream, &server_body, start, end);
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("large.bin");
        let events = Arc::new(Mutex::new(Vec::new()));
        let collect = events.clone();
        let summary = download(
            &request(&server.url, &destination, Some(total), Some(&expected_sha)),
            None,
            move |progress| collect.lock().unwrap().push(progress),
        )
        .await
        .expect("parallel range download succeeds");
        drop(server);
        assert_eq!(
            *gate.0.lock().unwrap(),
            6,
            "all six workers were active together"
        );
        let mut starts: Vec<u64> = ranges
            .lock()
            .unwrap()
            .iter()
            .map(|(start, _)| *start)
            .collect();
        starts.sort_unstable();
        assert_eq!(
            starts,
            vec![
                0,
                4 * 1024 * 1024,
                8 * 1024 * 1024,
                12 * 1024 * 1024,
                16 * 1024 * 1024,
                20 * 1024 * 1024
            ]
        );
        assert_eq!(fs::read(&destination).unwrap(), *body);
        assert_eq!(summary.bytes, total);
        assert_eq!(summary.resumed_from, 0);
        assert_eq!(summary.downloaded_bytes, total);
        assert_eq!(summary.sha256, expected_sha);
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.bytes_done == total && event.bytes_total == Some(total))
        );
        assert!(!root.path().join("large.bin.part").exists());
        assert!(!root.path().join("large.bin.parts.json").exists());
        assert!(!root.path().join("large.bin.parts.json.tmp").exists());
    }

    #[tokio::test]
    async fn paused_range_download_checkpoints_and_resume_requests_only_remaining_ranges() {
        let config = ParallelConfig {
            threshold_bytes: 256 * 1024,
            chunk_size: 128 * 1024,
            workers: 6,
        };
        let chunk = config.chunk_size;
        let chunk_count = 8_u64;
        let total = chunk * chunk_count;
        let body: Arc<Vec<u8>> = Arc::new(
            (0..total)
                .map(|index| (index.wrapping_mul(17).wrapping_add(3) % 241) as u8)
                .collect(),
        );
        let expected_sha = sha256_hex(&body);
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let release_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let server_body = body.clone();
        let server_ranges = ranges.clone();
        let server_gate = release_gate.clone();
        let server = serve_concurrent(move |mut stream, request| {
            if request.starts_with("HEAD ") {
                respond(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", total.to_string()),
                    ],
                    &[],
                );
                return;
            }
            let (start, end) = requested_range(&request).expect("range request");
            server_ranges.lock().unwrap().push((start, end));
            let allowed = start == 0 || start == 2 * chunk;
            if !allowed {
                let (lock, ready) = &*server_gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    let (next, timeout) = ready
                        .wait_timeout(released, Duration::from_secs(3))
                        .unwrap();
                    released = next;
                    if timeout.timed_out() {
                        return;
                    }
                }
            }
            respond_range(&mut stream, &server_body, start, end);
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("resumable.bin");
        let cancel = CancelFlag::new();
        let cancel_on_two_chunks = cancel.clone();
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            download_with_parallel_policy(
                &request(&server.url, &destination, Some(total), Some(&expected_sha)),
                Some(&cancel),
                move |progress| {
                    if progress.bytes_done >= 2 * chunk {
                        cancel_on_two_chunks.request();
                    }
                },
                1,
                Duration::from_millis(1),
                config,
            ),
        )
        .await
        .expect("pause returns promptly")
        .expect_err("cancelled parallel download");
        assert_eq!(first.code, "download_cancelled");
        let checkpoint_path = root.path().join("resumable.bin.parts.json");
        let part_path = root.path().join("resumable.bin.part");
        assert!(part_path.is_file());
        assert_eq!(fs::metadata(&part_path).unwrap().len(), total);
        let checkpoint: RangeCheckpoint =
            serde_json::from_slice(&fs::read(&checkpoint_path).unwrap())
                .expect("checkpoint persists");
        assert!(!checkpoint.completed_ranges.is_empty());
        assert!(checkpoint.completed_ranges.len() < chunk_count as usize);
        let mut completed = vec![false; chunk_count as usize];
        for range in &checkpoint.completed_ranges {
            for (index, done) in completed.iter_mut().enumerate() {
                let chunk_start = index as u64 * chunk;
                let chunk_end = chunk_start + chunk - 1;
                if range.start <= chunk_start && range.end >= chunk_end {
                    *done = true;
                }
            }
        }
        let resumed_bytes = completed.iter().filter(|done| **done).count() as u64 * chunk;
        let expected_starts: Vec<u64> = completed
            .iter()
            .enumerate()
            .filter(|(_, done)| !**done)
            .map(|(index, _)| index as u64 * chunk)
            .collect();
        ranges.lock().unwrap().clear();
        {
            let (lock, ready) = &*release_gate;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }

        let summary = download_with_parallel_policy(
            &request(&server.url, &destination, Some(total), Some(&expected_sha)),
            None,
            |_| {},
            1,
            Duration::from_millis(1),
            config,
        )
        .await
        .expect("resume finishes remaining ranges");
        let mut resumed_starts: Vec<u64> = ranges
            .lock()
            .unwrap()
            .iter()
            .map(|(start, _)| *start)
            .collect();
        resumed_starts.sort_unstable();
        assert_eq!(resumed_starts, expected_starts);
        assert_eq!(summary.resumed_from, resumed_bytes);
        assert_eq!(summary.downloaded_bytes, total - resumed_bytes);
        assert_eq!(fs::read(&destination).unwrap(), *body);
        assert_eq!(summary.sha256, expected_sha);
        assert!(!part_path.exists());
        assert!(!checkpoint_path.exists());
        drop(server);
    }

    #[tokio::test]
    async fn server_ignoring_range_with_200_falls_back_to_a_clean_single_stream_download() {
        let config = ParallelConfig {
            threshold_bytes: 64 * 1024,
            chunk_size: 64 * 1024,
            workers: 6,
        };
        let total = 256 * 1024_u64;
        let body: Arc<Vec<u8>> = Arc::new(
            (0..total)
                .map(|index| (index.wrapping_mul(13).wrapping_add(5) % 251) as u8)
                .collect(),
        );
        let expected_sha = sha256_hex(&body);
        let range_gets = Arc::new(AtomicUsize::new(0));
        let plain_gets = Arc::new(AtomicUsize::new(0));
        let server_body = body.clone();
        let server_ranges = range_gets.clone();
        let server_plain = plain_gets.clone();
        let server = serve_concurrent(move |mut stream, request| {
            if request.starts_with("HEAD ") {
                respond(
                    &mut stream,
                    "200 OK",
                    &[
                        ("Accept-Ranges", "bytes".to_owned()),
                        ("Content-Length", total.to_string()),
                    ],
                    &[],
                );
                return;
            }
            if requested_range(&request).is_some() {
                server_ranges.fetch_add(1, Ordering::SeqCst);
            } else {
                server_plain.fetch_add(1, Ordering::SeqCst);
            }
            respond(
                &mut stream,
                "200 OK",
                &[("Content-Length", total.to_string())],
                &server_body,
            );
        });
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("fallback.bin");
        let summary = download_with_parallel_policy(
            &request(&server.url, &destination, Some(total), Some(&expected_sha)),
            None,
            |_| {},
            1,
            Duration::from_millis(1),
            config,
        )
        .await
        .expect("single-stream fallback completes");
        drop(server);
        assert!(range_gets.load(Ordering::SeqCst) >= 1);
        assert_eq!(plain_gets.load(Ordering::SeqCst), 1);
        assert_eq!(summary.bytes, total);
        assert_eq!(summary.sha256, expected_sha);
        assert_eq!(fs::read(&destination).unwrap(), *body);
        assert!(!root.path().join("fallback.bin.part").exists());
        assert!(!root.path().join("fallback.bin.parts.json").exists());
        assert!(!root.path().join("fallback.bin.parts.json.tmp").exists());
    }

    #[test]
    fn progress_throttle_emits_initial_first_bytes_and_forced_final_updates() {
        let mut updates = Vec::new();
        let mut callback = |progress: DownloadProgress| updates.push(progress);
        let mut emitter = ThrottledProgress::new(&mut callback);
        let update = |bytes_done| DownloadProgress {
            bytes_done,
            bytes_total: Some(100_000),
            resumed_from: 0,
        };
        emitter.emit(update(0));
        emitter.emit(update(4096));
        emitter.emit(update(8192));
        emitter.emit(update(12288));
        emitter.force(update(100_000));
        let done: Vec<u64> = updates.iter().map(|progress| progress.bytes_done).collect();
        assert_eq!(done, vec![0, 4096, 100_000]);
    }
}
