//! Native multi-core prefetch for Mango's Steam CDN chunk cache.
//!
//! Mango 0.1.14 stores raw encrypted/compressed CDN chunk bytes at
//! `<mango-work>/depot/<depot_id>/chunk/<sha>`. This module fills only that
//! exact cache format. It never decrypts, decompresses, verifies, or assembles
//! game files: `steam_unpack` does that natively in one pass, while Mango
//! remains the manifest/key provider and fallback materializer. All HTTP work
//! is upgradeable to HTTP/2 through one pooled `reqwest::Client`, with bounded
//! Tokio workers, adaptive CDN ranking, cooperative cancellation, and atomic
//! temporary-file commits.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT, ACCEPT_ENCODING};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use crate::cancel::CancelFlag;

/// Steam's public unauthenticated content-server directory for cell 0.
pub const STEAM_DIRECTORY_URL: &str = "https://api.steampowered.com/IContentServerDirectoryService/GetServersForSteamPipe/v1/?cell_id=0";
const STEAM_DIRECTORY_RESPONSE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Tunable worker cap. The production pool uses the upper end supported here;
/// callers and tests may lower it, and values are clamped to 1..=96.
pub const DEFAULT_CDN_CONCURRENCY: usize = 96;
pub const MAX_CDN_CONCURRENCY: usize = 96;

/// HTTPS members of `steam-manifest-tools@0.1.14`'s `DEFAULT_HOSTS` list.
/// Mango's two plain-HTTP China hosts are intentionally excluded because this
/// prefetcher accepts HTTPS CDN endpoints only.
pub const MANGO_FALLBACK_CDN_HOSTS: [&str; 18] = [
    "https://cache8-sto1.steamcontent.com",
    "https://cache6-sto1.steamcontent.com",
    "https://cache1-sto1.steamcontent.com",
    "https://cache2-sto1.steamcontent.com",
    "https://cache3-sto1.steamcontent.com",
    "https://cache7-sto1.steamcontent.com",
    "https://cache2-sto2.steamcontent.com",
    "https://cache6-sto2.steamcontent.com",
    "https://cache1-sto2.steamcontent.com",
    "https://cache9-sto1.steamcontent.com",
    "https://cache4-sto2.steamcontent.com",
    "https://cache4-sto1.steamcontent.com",
    "https://cache5-sto1.steamcontent.com",
    "https://cache3-sto2.steamcontent.com",
    "https://cache5-sto2.steamcontent.com",
    "https://steampipe.akamaized.net",
    "https://fastly.cdn.steampipe.steamcontent.com",
    "https://google2.cdn.steampipe.steamcontent.com",
];

const DIRECTORY_TIMEOUT: Duration = Duration::from_secs(4);
const HOST_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CDN_REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const HOST_QUARANTINE_BASE: Duration = Duration::from_secs(2);
const HOST_QUARANTINE_MAX: Duration = Duration::from_secs(30);
const MAX_CHUNK_ATTEMPTS: usize = 12;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamChunk {
    /// Lowercase 40-character SHA-1 hex used as Mango's cache filename.
    pub sha: String,
    /// Logical uncompressed size reported by Mango's `to-json` manifest.
    pub original_bytes: u64,
    /// Steam's compressed size metadata, when present in the manifest.
    pub compressed_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamChunkPlan {
    pub chunks: Vec<SteamChunk>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ManifestChunkError {
    #[error("manifest JSON is invalid: {0}")]
    InvalidJson(String),
    #[error("manifest contains an invalid chunk: {0}")]
    InvalidChunk(String),
    #[error("manifest repeats chunk {sha} with conflicting sizes")]
    ConflictingChunkSize { sha: String },
    #[error("manifest contains no file chunks")]
    NoChunks,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    #[serde(default)]
    files: Vec<RawFile>,
}

#[derive(Debug, Deserialize)]
struct RawFile {
    #[serde(default)]
    chunks: Vec<RawChunk>,
}

#[derive(Debug, Deserialize)]
struct RawChunk {
    sha: String,
    cb_original: u64,
    #[serde(default)]
    cb_compressed: Option<u64>,
}

/// Parse the JSON emitted by `openwf-worker to-json <depot> <manifest>`.
/// Chunk SHA IDs are normalized to lowercase, first-seen order is retained,
/// duplicates are removed, and differing sizes for one SHA are rejected.
pub fn parse_manifest_chunks(bytes: &[u8]) -> Result<SteamChunkPlan, ManifestChunkError> {
    let manifest: RawManifest = serde_json::from_slice(bytes)
        .map_err(|error| ManifestChunkError::InvalidJson(error.to_string()))?;
    let mut chunks: Vec<SteamChunk> = Vec::new();
    let mut by_sha = std::collections::HashMap::new();
    for file in manifest.files {
        for chunk in file.chunks {
            if chunk.sha.len() != 40 || !chunk.sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ManifestChunkError::InvalidChunk(format!(
                    "SHA ID {:?} is not 40 hexadecimal characters",
                    chunk.sha
                )));
            }
            let sha = chunk.sha.to_ascii_lowercase();
            if let Some(&index) = by_sha.get(&sha) {
                let existing: &SteamChunk = &chunks[index];
                if existing.original_bytes != chunk.cb_original {
                    return Err(ManifestChunkError::ConflictingChunkSize { sha });
                }
                continue;
            }
            by_sha.insert(sha.clone(), chunks.len());
            chunks.push(SteamChunk {
                sha,
                original_bytes: chunk.cb_original,
                compressed_bytes: chunk.cb_compressed,
            });
        }
    }
    if chunks.is_empty() {
        return Err(ManifestChunkError::NoChunks);
    }
    let total_bytes = chunks.iter().fold(0_u64, |total, chunk| {
        total.saturating_add(chunk.original_bytes)
    });
    Ok(SteamChunkPlan {
        chunks,
        total_bytes,
    })
}

/// Mango's exact chunk-cache directory below its working directory.
pub fn mango_chunk_cache_directory(working_directory: &Path, depot_id: &str) -> PathBuf {
    working_directory.join("depot").join(depot_id).join("chunk")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchProgress {
    pub chunks_done: u64,
    pub chunks_total: u64,
    /// Logical bytes in completed chunks (including reused non-empty cache
    /// entries), matching Mango's original chunk sizes rather than compressed
    /// wire bytes.
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub cached_chunks: u64,
    pub downloaded_chunks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTransferStats {
    pub base_url: String,
    pub successes: u64,
    pub failures: u64,
    pub quarantined: bool,
    pub average_latency_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchSummary {
    pub chunks_total: u64,
    pub chunks_cached: u64,
    pub chunks_downloaded: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Raw CDN bytes written by this run, excluding reused cache entries.
    pub wire_bytes: u64,
    pub hosts: Vec<HostTransferStats>,
    pub used_fallback_hosts: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Error)]
pub enum PrefetchError {
    #[error("Steam CDN prefetch was cancelled; completed chunks are retained for resume")]
    Cancelled,
    #[error("invalid Steam CDN prefetch request: {0}")]
    InvalidRequest(String),
    #[error("Steam CDN HTTP client could not be created: {0}")]
    Client(String),
    #[error("Steam CDN host discovery failed: {0}")]
    Discovery(String),
    #[error("Steam CDN prefetch filesystem error: {0}")]
    Io(String),
    #[error(
        "chunk {sha} could not be downloaded from any healthy CDN host after {attempts} attempts: {last_error}"
    )]
    ChunkFailed {
        sha: String,
        attempts: usize,
        last_error: String,
    },
}

impl PrefetchError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedHost {
    pub base_url: String,
    pub latency_ms: u64,
}

#[derive(Debug, Clone)]
pub struct HostDiscovery {
    pub ranked: Vec<RankedHost>,
    pub candidate_count: usize,
    pub failed_probes: usize,
    pub used_fallback: bool,
    pub note: Option<String>,
}

fn valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn normalize_https_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let candidate = if trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else if trimmed.contains("://") {
        return None;
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&candidate).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return None;
    }
    let host = url.host_str()?;
    if !valid_hostname(host) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    })
}

fn directory_server_requires_auth(server: &serde_json::Map<String, serde_json::Value>) -> bool {
    server.iter().any(|(key, value)| {
        let key = key.to_ascii_lowercase();
        let requires = key == "auth_required"
            || key == "requires_auth"
            || key == "requires_authentication"
            || key == "requires_auth_token"
            || (key.contains("auth") && key.contains("require"));
        requires
            && match value {
                serde_json::Value::Bool(required) => *required,
                serde_json::Value::String(token) => !token.trim().is_empty(),
                _ => false,
            }
    })
}

fn directory_server_supports_https(server: &serde_json::Map<String, serde_json::Value>) -> bool {
    match server.get("https_support") {
        Some(serde_json::Value::Bool(supported)) => *supported,
        Some(serde_json::Value::String(support)) => !matches!(
            support.trim().to_ascii_lowercase().as_str(),
            "" | "none" | "false" | "no" | "disabled" | "unsupported" | "not_supported"
        ),
        _ => false,
    }
}

/// Filter the public Steam directory response to direct HTTPS `SteamCache` or
/// `CDN` entries, excluding China-only and auth-required servers.
pub fn parse_steam_directory(body: &[u8]) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let servers = value
        .pointer("/response/servers")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "response.servers is missing".to_owned())?;
    let mut hosts = Vec::new();
    let mut seen = HashSet::new();
    for server in servers {
        let Some(server) = server.as_object() else {
            continue;
        };
        let kind = server.get("type").and_then(serde_json::Value::as_str);
        if !matches!(kind, Some("SteamCache" | "CDN")) {
            continue;
        }
        if server
            .get("steam_china_only")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
            || directory_server_requires_auth(server)
            || !directory_server_supports_https(server)
        {
            continue;
        }
        let raw_host = server
            .get("host")
            .and_then(serde_json::Value::as_str)
            .or_else(|| server.get("vhost").and_then(serde_json::Value::as_str));
        let Some(base_url) = raw_host.and_then(normalize_https_host) else {
            continue;
        };
        if seen.insert(base_url.clone()) {
            hosts.push(base_url);
        }
    }
    Ok(hosts)
}

async fn fetch_steam_directory(client: &Client) -> Result<Vec<String>, String> {
    let mut response = client
        .get(STEAM_DIRECTORY_URL)
        .header(ACCEPT, "application/json")
        .timeout(DIRECTORY_TIMEOUT)
        .send()
        .await
        .map_err(|error| format!("Steam directory request failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Steam directory returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let body = crate::http_limits::read_response_bytes(
        &mut response,
        STEAM_DIRECTORY_RESPONSE_LIMIT_BYTES,
    )
    .await
    .map_err(|error| format!("Steam directory response failed: {error}"))?;
    parse_steam_directory(&body)
}

/// Probe candidate HTTPS bases in parallel and return reachable hosts ordered
/// by response-header latency. A root 404 is a healthy reachable edge; 429,
/// 408, auth failures and 5xx are unhealthy.
pub async fn rank_hosts(
    client: &Client,
    hosts: Vec<String>,
    timeout: Duration,
    cancel: Option<&CancelFlag>,
) -> Result<Vec<RankedHost>, PrefetchError> {
    let mut probes = JoinSet::new();
    for (index, host) in hosts.iter().cloned().enumerate() {
        let client = client.clone();
        probes.spawn(async move {
            let started = Instant::now();
            let outcome = client
                .get(format!("{host}/"))
                .header(ACCEPT_ENCODING, "identity")
                .timeout(timeout)
                .send()
                .await;
            let healthy = outcome.is_ok_and(|response| {
                let status = response.status();
                !(status == StatusCode::TOO_MANY_REQUESTS
                    || status == StatusCode::REQUEST_TIMEOUT
                    || status == StatusCode::UNAUTHORIZED
                    || status == StatusCode::FORBIDDEN
                    || status.is_server_error())
            });
            (index, healthy.then(|| started.elapsed().as_millis() as u64))
        });
    }
    let mut ranked = Vec::new();
    loop {
        if cancel.is_some_and(CancelFlag::is_requested) {
            probes.abort_all();
            return Err(PrefetchError::Cancelled);
        }
        let joined = match cancel {
            Some(flag) => tokio::select! {
                biased;
                () = flag.requested() => {
                    probes.abort_all();
                    return Err(PrefetchError::Cancelled);
                }
                joined = probes.join_next() => joined,
            },
            None => probes.join_next().await,
        };
        let Some(joined) = joined else {
            break;
        };
        if let Ok((index, Some(latency_ms))) = joined {
            let base_url = hosts[index].clone();
            ranked.push(RankedHost {
                base_url,
                latency_ms: latency_ms.max(1),
            });
        }
    }
    ranked.sort_by(|left, right| {
        left.latency_ms
            .cmp(&right.latency_ms)
            .then_with(|| left.base_url.cmp(&right.base_url))
    });
    Ok(ranked)
}

/// Query the Steam directory, fall back to Mango's HTTPS host list when the
/// directory is unreachable or yields no usable hosts, then probe and rank.
pub async fn discover_hosts(
    client: &Client,
    probe_timeout: Duration,
    cancel: Option<&CancelFlag>,
) -> Result<HostDiscovery, PrefetchError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(PrefetchError::Cancelled);
    }
    let api_result = match cancel {
        Some(flag) => tokio::select! {
            biased;
            () = flag.requested() => return Err(PrefetchError::Cancelled),
            result = fetch_steam_directory(client) => result,
        },
        None => fetch_steam_directory(client).await,
    };
    let (mut candidates, used_fallback, note) = match api_result {
        Ok(hosts) if !hosts.is_empty() => (hosts, false, None),
        Ok(_) => (
            MANGO_FALLBACK_CDN_HOSTS
                .iter()
                .filter_map(|host| normalize_https_host(host))
                .collect::<Vec<_>>(),
            true,
            Some("Steam directory returned no usable HTTPS CDN hosts".to_owned()),
        ),
        Err(error) => (
            MANGO_FALLBACK_CDN_HOSTS
                .iter()
                .filter_map(|host| normalize_https_host(host))
                .collect::<Vec<_>>(),
            true,
            Some(error),
        ),
    };
    let mut seen = HashSet::new();
    candidates.retain(|host| seen.insert(host.clone()));
    let candidate_count = candidates.len();
    let ranked = rank_hosts(client, candidates, probe_timeout, cancel).await?;
    let failed_probes = candidate_count.saturating_sub(ranked.len());
    Ok(HostDiscovery {
        ranked,
        candidate_count,
        failed_probes,
        used_fallback,
        note,
    })
}

fn build_cdn_client(request_timeout: Duration) -> Result<Client, PrefetchError> {
    Client::builder()
        .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(4).min(request_timeout))
        .timeout(request_timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(MAX_CDN_CONCURRENCY)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .http2_keep_alive_interval(Some(Duration::from_secs(20)))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_adaptive_window(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| PrefetchError::Client(error.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostFailure {
    RateLimited,
    Timeout,
    ServerError,
    Network,
    Incomplete,
    OtherStatus(u16),
}

impl HostFailure {
    fn description(self) -> String {
        match self {
            Self::RateLimited => "HTTP 429 rate limit".to_owned(),
            Self::Timeout => "request timeout".to_owned(),
            Self::ServerError => "CDN server error".to_owned(),
            Self::Network => "network error".to_owned(),
            Self::Incomplete => "incomplete response body".to_owned(),
            Self::OtherStatus(status) => format!("HTTP {status}"),
        }
    }

    fn immediately_quarantines(self) -> bool {
        !matches!(self, Self::OtherStatus(_))
    }
}

#[derive(Debug)]
struct HostState {
    base_url: String,
    average_latency_ms: f64,
    in_flight: usize,
    consecutive_failures: u32,
    successes: u64,
    failures: u64,
    quarantined_until: Option<Instant>,
}

impl HostState {
    fn is_quarantined(&self, now: Instant) -> bool {
        self.quarantined_until.is_some_and(|until| until > now)
    }

    fn score(&self, now: Instant) -> f64 {
        if self.is_quarantined(now) {
            return f64::INFINITY;
        }
        let latency = self.average_latency_ms.max(1.0);
        let concurrency_wait = (self.in_flight + 1) as f64;
        let failure_penalty = 1.0 + f64::from(self.consecutive_failures) * 2.0;
        latency * concurrency_wait * failure_penalty
    }
}

#[derive(Debug)]
struct HostTracker {
    hosts: Vec<HostState>,
}

impl HostTracker {
    fn new(ranked: &[RankedHost]) -> Self {
        Self {
            hosts: ranked
                .iter()
                .map(|host| HostState {
                    base_url: host.base_url.clone(),
                    average_latency_ms: host.latency_ms.max(1) as f64,
                    in_flight: 0,
                    consecutive_failures: 0,
                    successes: 0,
                    failures: 0,
                    quarantined_until: None,
                })
                .collect(),
        }
    }

    /// Select the lowest estimated-wait healthy host, preferring a different
    /// host from the previous failed attempt when one is available.
    fn try_acquire(
        &mut self,
        avoid: Option<usize>,
        now: Instant,
    ) -> Result<usize, Option<Duration>> {
        let has_alternative = self
            .hosts
            .iter()
            .enumerate()
            .any(|(index, host)| Some(index) != avoid && !host.is_quarantined(now));
        let mut best: Option<(usize, f64)> = None;
        for (index, host) in self.hosts.iter().enumerate() {
            if host.is_quarantined(now) || (has_alternative && Some(index) == avoid) {
                continue;
            }
            let score = host.score(now);
            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((index, score));
            }
        }
        if let Some((index, _)) = best {
            self.hosts[index].in_flight += 1;
            return Ok(index);
        }
        let next = self
            .hosts
            .iter()
            .filter(|host| host.quarantined_until.is_some())
            .filter_map(|host| {
                host.quarantined_until
                    .map(|until| until.saturating_duration_since(now))
            })
            .filter(|remaining| !remaining.is_zero())
            .min();
        Err(next)
    }

    fn release(&mut self, index: usize) {
        self.hosts[index].in_flight = self.hosts[index].in_flight.saturating_sub(1);
    }

    fn record_success(&mut self, index: usize, elapsed: Duration) {
        let host = &mut self.hosts[index];
        host.in_flight = host.in_flight.saturating_sub(1);
        host.successes = host.successes.saturating_add(1);
        host.consecutive_failures = 0;
        host.quarantined_until = None;
        let observed_ms = (elapsed.as_secs_f64() * 1000.0).clamp(1.0, 120_000.0);
        host.average_latency_ms = (host.average_latency_ms * 0.75) + (observed_ms * 0.25);
    }

    fn record_failure(&mut self, index: usize, failure: HostFailure, now: Instant) {
        let host = &mut self.hosts[index];
        host.in_flight = host.in_flight.saturating_sub(1);
        host.failures = host.failures.saturating_add(1);
        host.consecutive_failures = host.consecutive_failures.saturating_add(1);
        if failure.immediately_quarantines() || host.consecutive_failures >= 2 {
            let shift = host.consecutive_failures.saturating_sub(1).min(4);
            let duration = HOST_QUARANTINE_BASE
                .saturating_mul(1_u32 << shift)
                .min(HOST_QUARANTINE_MAX);
            host.quarantined_until = Some(now + duration);
        }
    }

    fn stats(&self, now: Instant) -> Vec<HostTransferStats> {
        self.hosts
            .iter()
            .map(|host| HostTransferStats {
                base_url: host.base_url.clone(),
                successes: host.successes,
                failures: host.failures,
                quarantined: host.is_quarantined(now),
                average_latency_ms: host.average_latency_ms.round() as u64,
            })
            .collect()
    }
}

struct CacheScan {
    missing: Vec<SteamChunk>,
    cached_chunks: u64,
    cached_bytes: u64,
    total_chunks: u64,
    total_bytes: u64,
}

fn scan_cache_blocking(
    cache_directory: PathBuf,
    chunks: Vec<SteamChunk>,
) -> Result<CacheScan, PrefetchError> {
    std::fs::create_dir_all(&cache_directory).map_err(|error| {
        PrefetchError::Io(format!(
            "could not create Mango chunk cache {}: {error}",
            cache_directory.display()
        ))
    })?;
    let directory_metadata = std::fs::symlink_metadata(&cache_directory).map_err(|error| {
        PrefetchError::Io(format!(
            "could not inspect Mango chunk cache {}: {error}",
            cache_directory.display()
        ))
    })?;
    if !directory_metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&cache_directory, &directory_metadata)
    {
        return Err(PrefetchError::Io(format!(
            "Mango chunk cache {} is not a normal directory",
            cache_directory.display()
        )));
    }
    let total_chunks = chunks.len() as u64;
    let total_bytes = chunks.iter().fold(0_u64, |total, chunk| {
        total.saturating_add(chunk.original_bytes)
    });
    let known: HashSet<&str> = chunks.iter().map(|chunk| chunk.sha.as_str()).collect();
    // One directory read replaces per-manifest-chunk symlink_metadata calls.
    // Only manifest-owned names are inspected; unrelated cache files remain
    // untouched, just as they were when each chunk path was checked directly.
    let mut existing_regular = HashSet::new();
    let mut empty_regular = HashSet::new();
    for entry in std::fs::read_dir(&cache_directory).map_err(|error| {
        PrefetchError::Io(format!(
            "could not read Mango chunk cache {}: {error}",
            cache_directory.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            PrefetchError::Io(format!(
                "could not read an entry in Mango chunk cache {}: {error}",
                cache_directory.display()
            ))
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !known.contains(name.as_str()) {
            continue;
        }
        let path = entry.path();
        let metadata = entry.metadata().map_err(|error| {
            PrefetchError::Io(format!(
                "could not inspect cached chunk {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.file_type().is_file()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
        {
            return Err(PrefetchError::Io(format!(
                "cached chunk path {} is not a regular non-reparse file",
                path.display()
            )));
        }
        if metadata.len() > 0 {
            existing_regular.insert(name);
        } else {
            empty_regular.insert(name);
        }
    }
    let mut cached_chunks = 0_u64;
    let mut cached_bytes = 0_u64;
    let mut missing = Vec::new();
    for chunk in chunks {
        if existing_regular.contains(&chunk.sha) {
            cached_chunks = cached_chunks.saturating_add(1);
            cached_bytes = cached_bytes.saturating_add(chunk.original_bytes);
        } else if empty_regular.remove(&chunk.sha) {
            let path = cache_directory.join(&chunk.sha);
            std::fs::remove_file(&path).map_err(|error| {
                PrefetchError::Io(format!(
                    "could not remove empty cached chunk {}: {error}",
                    path.display()
                ))
            })?;
            missing.push(chunk);
        } else {
            missing.push(chunk);
        }
    }
    Ok(CacheScan {
        missing,
        cached_chunks,
        cached_bytes,
        total_chunks,
        total_bytes,
    })
}

async fn scan_cache(
    cache_directory: PathBuf,
    chunks: Vec<SteamChunk>,
) -> Result<CacheScan, PrefetchError> {
    tokio::task::spawn_blocking(move || scan_cache_blocking(cache_directory, chunks))
        .await
        .map_err(|error| PrefetchError::Io(format!("cache scan task failed: {error}")))?
}

struct PrefetchCounters {
    completed_chunks: AtomicU64,
    completed_bytes: AtomicU64,
    wire_bytes: AtomicU64,
}

impl PrefetchCounters {
    fn new(cached_chunks: u64, cached_bytes: u64) -> Self {
        Self {
            completed_chunks: AtomicU64::new(cached_chunks),
            completed_bytes: AtomicU64::new(cached_bytes),
            wire_bytes: AtomicU64::new(0),
        }
    }

    fn snapshot(&self, scan: &CacheScan) -> PrefetchProgress {
        let chunks_done = self
            .completed_chunks
            .load(Ordering::Acquire)
            .min(scan.total_chunks);
        let bytes_done = self
            .completed_bytes
            .load(Ordering::Acquire)
            .min(scan.total_bytes);
        PrefetchProgress {
            chunks_done,
            chunks_total: scan.total_chunks,
            bytes_done,
            bytes_total: scan.total_bytes,
            cached_chunks: scan.cached_chunks,
            downloaded_chunks: chunks_done.saturating_sub(scan.cached_chunks),
        }
    }
}

enum AttemptError {
    Cancelled,
    Host {
        failure: HostFailure,
        message: String,
    },
    LocalIo(String),
}

fn classify_reqwest_error(error: &reqwest::Error) -> HostFailure {
    if error.is_timeout() {
        HostFailure::Timeout
    } else if error.is_body() {
        HostFailure::Incomplete
    } else {
        HostFailure::Network
    }
}

async fn remove_temporary(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

async fn download_chunk_attempt(
    client: &Client,
    url: &str,
    temporary: &Path,
    final_path: &Path,
    cancel: Option<&CancelFlag>,
) -> Result<u64, AttemptError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(AttemptError::Cancelled);
    }
    let request = client.get(url).header(ACCEPT_ENCODING, "identity").send();
    let response = match cancel {
        Some(flag) => tokio::select! {
            biased;
            () = flag.requested() => return Err(AttemptError::Cancelled),
            response = request => response,
        },
        None => request.await,
    };
    let mut response = match response {
        Ok(response) => response,
        Err(error) => {
            return Err(AttemptError::Host {
                failure: classify_reqwest_error(&error),
                message: format!("request failed: {error}"),
            });
        }
    };
    let status = response.status();
    if status != StatusCode::OK {
        let failure = match status.as_u16() {
            429 => HostFailure::RateLimited,
            408 => HostFailure::Timeout,
            500..=599 => HostFailure::ServerError,
            other => HostFailure::OtherStatus(other),
        };
        return Err(AttemptError::Host {
            failure,
            message: format!("HTTP {}", status.as_u16()),
        });
    }
    let expected_length = response.content_length();
    if expected_length == Some(0) {
        return Err(AttemptError::Host {
            failure: HostFailure::Incomplete,
            message: "CDN returned an empty chunk".to_owned(),
        });
    }
    let mut chunk_bytes = Vec::with_capacity(
        expected_length
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0)
            .min(16 * 1024 * 1024),
    );
    loop {
        let next = match cancel {
            Some(flag) => tokio::select! {
                biased;
                () = flag.requested() => return Err(AttemptError::Cancelled),
                next = response.chunk() => next,
            },
            None => response.chunk().await,
        };
        match next {
            Ok(Some(bytes)) => {
                if bytes.is_empty() {
                    continue;
                }
                chunk_bytes.extend_from_slice(&bytes);
            }
            Ok(None) => break,
            Err(error) => {
                return Err(AttemptError::Host {
                    failure: classify_reqwest_error(&error),
                    message: format!("response body failed: {error}"),
                });
            }
        }
    }
    let written = chunk_bytes.len() as u64;
    if written == 0 {
        return Err(AttemptError::Host {
            failure: HostFailure::Incomplete,
            message: "CDN returned an empty chunk".to_owned(),
        });
    }
    if expected_length.is_some_and(|length| length != written) {
        return Err(AttemptError::Host {
            failure: HostFailure::Incomplete,
            message: format!(
                "CDN response length was {written} bytes, expected {}",
                expected_length.unwrap_or(written)
            ),
        });
    }
    // A chunk is roughly 1 MiB. Assemble it in memory and emit one file write
    // rather than issuing many tiny writes plus a per-chunk fsync.
    let mut file = tokio::fs::File::create(temporary).await.map_err(|error| {
        AttemptError::LocalIo(format!(
            "could not create temporary chunk {}: {error}",
            temporary.display()
        ))
    })?;
    file.write_all(&chunk_bytes).await.map_err(|error| {
        AttemptError::LocalIo(format!(
            "could not write temporary chunk {}: {error}",
            temporary.display()
        ))
    })?;
    file.flush().await.map_err(|error| {
        AttemptError::LocalIo(format!(
            "could not flush temporary chunk {}: {error}",
            temporary.display()
        ))
    })?;
    drop(file);
    tokio::fs::rename(temporary, final_path)
        .await
        .map_err(|error| {
            AttemptError::LocalIo(format!(
                "could not commit chunk {}: {error}",
                final_path.display()
            ))
        })?;
    Ok(written)
}

enum HostSelection {
    Acquired(usize),
    Wait(Duration),
}

fn acquire_host(
    tracker: &Arc<Mutex<HostTracker>>,
    avoid: Option<usize>,
) -> Result<HostSelection, PrefetchError> {
    let mut tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
    match tracker.try_acquire(avoid, Instant::now()) {
        Ok(index) => Ok(HostSelection::Acquired(index)),
        Err(next) => Ok(HostSelection::Wait(
            next.unwrap_or(Duration::from_millis(250))
                .min(Duration::from_millis(250))
                .max(Duration::from_millis(10)),
        )),
    }
}

async fn fetch_chunk_with_failover(
    client: &Client,
    cache_directory: &Path,
    depot_id: &str,
    chunk: &SteamChunk,
    tracker: &Arc<Mutex<HostTracker>>,
    cancel: Option<&CancelFlag>,
) -> Result<u64, PrefetchError> {
    let final_path = cache_directory.join(&chunk.sha);
    let temporary = cache_directory.join(format!("{}.tmp", chunk.sha));
    let mut last_error = String::new();
    let mut avoid = None;
    let mut attempts = 0_usize;
    while attempts < MAX_CHUNK_ATTEMPTS {
        if cancel.is_some_and(CancelFlag::is_requested) {
            remove_temporary(&temporary).await;
            return Err(PrefetchError::Cancelled);
        }
        let host_index = match acquire_host(tracker, avoid)? {
            HostSelection::Acquired(index) => index,
            HostSelection::Wait(delay) => {
                last_error = "all CDN hosts are cooling down after errors".to_owned();
                match cancel {
                    Some(flag) => tokio::select! {
                        biased;
                        () = flag.requested() => {
                            remove_temporary(&temporary).await;
                            return Err(PrefetchError::Cancelled);
                        }
                        () = tokio::time::sleep(delay) => {}
                    },
                    None => tokio::time::sleep(delay).await,
                }
                // Cooling down for a quarantined host is not a download
                // attempt and must not consume the bounded retry budget.
                continue;
            }
        };
        attempts += 1;
        let base_url = {
            let tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
            tracker.hosts[host_index].base_url.clone()
        };
        let url = format!("{base_url}/depot/{depot_id}/chunk/{}", chunk.sha);
        let started = Instant::now();
        match download_chunk_attempt(client, &url, &temporary, &final_path, cancel).await {
            Ok(written) => {
                let mut tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
                tracker.record_success(host_index, started.elapsed());
                return Ok(written);
            }
            Err(AttemptError::Cancelled) => {
                {
                    let mut tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
                    tracker.release(host_index);
                }
                remove_temporary(&temporary).await;
                return Err(PrefetchError::Cancelled);
            }
            Err(AttemptError::Host { failure, message }) => {
                {
                    let mut tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
                    tracker.record_failure(host_index, failure, Instant::now());
                }
                last_error = format!("{} from {base_url}: {message}", failure.description());
                avoid = Some(host_index);
                remove_temporary(&temporary).await;
            }
            Err(AttemptError::LocalIo(message)) => {
                {
                    let mut tracker = tracker.lock().unwrap_or_else(|error| error.into_inner());
                    tracker.release(host_index);
                }
                remove_temporary(&temporary).await;
                return Err(PrefetchError::Io(message));
            }
        }
    }
    Err(PrefetchError::ChunkFailed {
        sha: chunk.sha.clone(),
        attempts,
        last_error,
    })
}

async fn prefetch_worker(
    client: Client,
    cache_directory: PathBuf,
    depot_id: String,
    queue: Arc<Mutex<VecDeque<SteamChunk>>>,
    tracker: Arc<Mutex<HostTracker>>,
    counters: Arc<PrefetchCounters>,
    cancel: Option<CancelFlag>,
) -> Result<(), PrefetchError> {
    loop {
        if cancel.as_ref().is_some_and(CancelFlag::is_requested) {
            return Err(PrefetchError::Cancelled);
        }
        let chunk = {
            let mut queue = queue.lock().unwrap_or_else(|error| error.into_inner());
            queue.pop_front()
        };
        let Some(chunk) = chunk else {
            return Ok(());
        };
        match fetch_chunk_with_failover(
            &client,
            &cache_directory,
            &depot_id,
            &chunk,
            &tracker,
            cancel.as_ref(),
        )
        .await
        {
            Ok(wire_bytes) => {
                counters.completed_chunks.fetch_add(1, Ordering::AcqRel);
                counters
                    .completed_bytes
                    .fetch_add(chunk.original_bytes, Ordering::AcqRel);
                counters.wire_bytes.fetch_add(wire_bytes, Ordering::AcqRel);
            }
            Err(error) => return Err(error),
        }
    }
}

struct PrefetchRunContext<'a> {
    cache_directory: PathBuf,
    depot_id: String,
    ranked: &'a [RankedHost],
    client: Client,
    concurrency: usize,
}

async fn run_prefetch_scan<F>(
    context: PrefetchRunContext<'_>,
    scan: CacheScan,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
) -> Result<PrefetchSummary, PrefetchError>
where
    F: FnMut(&PrefetchProgress) + ?Sized,
{
    let PrefetchRunContext {
        cache_directory,
        depot_id,
        ranked,
        client,
        concurrency,
    } = context;
    let started = Instant::now();
    let counters = Arc::new(PrefetchCounters::new(scan.cached_chunks, scan.cached_bytes));
    progress(&counters.snapshot(&scan));
    if scan.missing.is_empty() {
        return Ok(PrefetchSummary {
            chunks_total: scan.total_chunks,
            chunks_cached: scan.cached_chunks,
            chunks_downloaded: 0,
            bytes_done: scan.total_bytes,
            bytes_total: scan.total_bytes,
            wire_bytes: 0,
            hosts: Vec::new(),
            used_fallback_hosts: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }
    if ranked.is_empty() {
        return Err(PrefetchError::Discovery(
            "no reachable HTTPS Steam CDN hosts were found".to_owned(),
        ));
    }
    let concurrency = concurrency.clamp(1, MAX_CDN_CONCURRENCY);
    let worker_count = concurrency.min(scan.missing.len());
    let queue = Arc::new(Mutex::new(VecDeque::from(scan.missing.clone())));
    let tracker = Arc::new(Mutex::new(HostTracker::new(ranked)));
    let cancel_owned = cancel.cloned();
    let mut workers = JoinSet::new();
    for _ in 0..worker_count {
        workers.spawn(prefetch_worker(
            client.clone(),
            cache_directory.clone(),
            depot_id.clone(),
            Arc::clone(&queue),
            Arc::clone(&tracker),
            Arc::clone(&counters),
            cancel_owned.clone(),
        ));
    }
    let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut first_error: Option<PrefetchError> = None;
    while !workers.is_empty() {
        tokio::select! {
            biased;
            joined = workers.join_next() => {
                let Some(joined) = joined else { break; };
                match joined {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        workers.abort_all();
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                    Err(error) => {
                        workers.abort_all();
                        if first_error.is_none() {
                            first_error = Some(PrefetchError::Io(format!("prefetch worker task failed: {error}")));
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                if !cancel.is_some_and(CancelFlag::is_requested) {
                    progress(&counters.snapshot(&scan));
                }
            }
        }
    }
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(PrefetchError::Cancelled);
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    let snapshot = counters.snapshot(&scan);
    if snapshot.chunks_done != scan.total_chunks {
        return Err(PrefetchError::Io(format!(
            "prefetch completed only {} of {} chunks",
            snapshot.chunks_done, scan.total_chunks
        )));
    }
    progress(&snapshot);
    let hosts = tracker
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .stats(Instant::now());
    Ok(PrefetchSummary {
        chunks_total: scan.total_chunks,
        chunks_cached: scan.cached_chunks,
        chunks_downloaded: snapshot.downloaded_chunks,
        bytes_done: snapshot.bytes_done,
        bytes_total: scan.total_bytes,
        wire_bytes: counters.wire_bytes.load(Ordering::Acquire),
        hosts,
        used_fallback_hosts: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn validate_depot_id(depot_id: &str) -> Result<(), PrefetchError> {
    if depot_id.is_empty()
        || depot_id.len() > 24
        || !depot_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(PrefetchError::InvalidRequest(
            "depot ID must contain digits only".to_owned(),
        ));
    }
    Ok(())
}

/// Download all missing non-empty Mango chunk-cache files using Steam's public
/// CDN directory and Mango's HTTPS fallback hosts. Progress counts logical
/// original bytes in completed chunks; completed atomic cache files survive
/// cancellation and are skipped by a later call.
pub async fn prefetch_missing_chunks<F>(
    working_directory: &Path,
    depot_id: &str,
    chunks: &[SteamChunk],
    concurrency: usize,
    cancel: Option<&CancelFlag>,
    mut progress: F,
) -> Result<PrefetchSummary, PrefetchError>
where
    F: FnMut(&PrefetchProgress) + Send,
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(PrefetchError::Cancelled);
    }
    validate_depot_id(depot_id)?;
    if chunks.is_empty() {
        return Err(PrefetchError::InvalidRequest(
            "manifest contains no chunks to prefetch".to_owned(),
        ));
    }
    let cache_directory = mango_chunk_cache_directory(working_directory, depot_id);
    let scan = scan_cache(cache_directory.clone(), chunks.to_vec()).await?;
    if scan.missing.is_empty() {
        let counters = PrefetchCounters::new(scan.cached_chunks, scan.cached_bytes);
        progress(&counters.snapshot(&scan));
        return Ok(PrefetchSummary {
            chunks_total: scan.total_chunks,
            chunks_cached: scan.cached_chunks,
            chunks_downloaded: 0,
            bytes_done: scan.total_bytes,
            bytes_total: scan.total_bytes,
            wire_bytes: 0,
            hosts: Vec::new(),
            used_fallback_hosts: false,
            elapsed_ms: 0,
        });
    }
    let client = build_cdn_client(CDN_REQUEST_TIMEOUT)?;
    let discovery = discover_hosts(&client, HOST_PROBE_TIMEOUT, cancel).await?;
    if discovery.ranked.is_empty() {
        return Err(PrefetchError::Discovery(format!(
            "{} candidate hosts failed HTTPS probes{}",
            discovery.candidate_count,
            discovery
                .note
                .as_ref()
                .map(|note| format!(" ({note})"))
                .unwrap_or_default()
        )));
    }
    let mut summary = run_prefetch_scan(
        PrefetchRunContext {
            cache_directory,
            depot_id: depot_id.to_owned(),
            ranked: &discovery.ranked,
            client,
            concurrency,
        },
        scan,
        cancel,
        &mut progress,
    )
    .await?;
    summary.used_fallback_hosts = discovery.used_fallback;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::{
        MANGO_FALLBACK_CDN_HOSTS, PrefetchError, PrefetchProgress, PrefetchRunContext, RankedHost,
        STEAM_DIRECTORY_URL, SteamChunk, build_cdn_client, mango_chunk_cache_directory,
        parse_manifest_chunks, parse_steam_directory, rank_hosts, run_prefetch_scan, scan_cache,
    };
    use crate::cancel::CancelFlag;
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{Barrier, Notify};

    #[derive(Clone)]
    enum TestMode {
        Healthy {
            barrier: Option<Arc<Barrier>>,
        },
        FixedStatus {
            root: u16,
            chunk: u16,
        },
        Delay(Duration),
        Gate {
            immediate: HashSet<String>,
            release: Arc<AtomicBool>,
            wake: Arc<Notify>,
        },
    }

    struct TestServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        max_active: Arc<AtomicUsize>,
        accept_task: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.accept_task.abort();
        }
    }

    impl TestServer {
        fn take_requests(&self) -> Vec<String> {
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
    }

    async fn start_server(mode: TestMode) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let requests_for_server = Arc::clone(&requests);
        let active_for_server = Arc::clone(&active);
        let max_for_server = Arc::clone(&max_active);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mode = mode.clone();
                let requests = Arc::clone(&requests_for_server);
                let active = Arc::clone(&active_for_server);
                let max_active = Arc::clone(&max_for_server);
                tokio::spawn(async move {
                    serve_connection(stream, mode, requests, active, max_active).await;
                });
            }
        });
        TestServer {
            base_url: format!("http://{address}"),
            requests,
            max_active,
            accept_task,
        }
    }

    fn chunk_sha(path: &str) -> Option<&str> {
        path.strip_prefix("/depot/")
            .and_then(|rest| rest.split_once("/chunk/"))
            .map(|(_, sha)| sha)
    }

    fn chunk_body(sha: &str) -> Vec<u8> {
        format!("mango-cache-chunk:{sha}").into_bytes()
    }

    async fn read_request_head(
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> Option<String> {
        let mut first = String::new();
        if reader.read_line(&mut first).await.ok()? == 0 {
            return None;
        }
        let mut content_length = 0_usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).await.ok()? == 0 {
                return None;
            }
            if header == "\r\n" || header == "\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        if content_length > 0 {
            let mut body = vec![0_u8; content_length];
            reader.read_exact(&mut body).await.ok()?;
        }
        Some(first.trim_end_matches(['\r', '\n']).to_owned())
    }

    fn reason_phrase(status: u16) -> &'static str {
        match status {
            200 => "OK",
            204 => "No Content",
            404 => "Not Found",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Status",
        }
    }

    async fn serve_connection(
        stream: TcpStream,
        mode: TestMode,
        requests: Arc<Mutex<Vec<String>>>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        while let Some(first) = read_request_head(&mut reader).await {
            let mut parts = first.split_whitespace();
            let _method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("/").to_owned();
            requests.lock().unwrap().push(path.clone());
            let current = active.fetch_add(1, Ordering::AcqRel) + 1;
            max_active.fetch_max(current, Ordering::AcqRel);
            let sha = chunk_sha(&path);
            let (status, body) = match &mode {
                TestMode::Healthy { barrier } => match sha {
                    Some(sha) => {
                        if let Some(barrier) = barrier {
                            barrier.wait().await;
                        }
                        (200, chunk_body(sha))
                    }
                    None => (404, b"not found".to_vec()),
                },
                TestMode::FixedStatus { root, chunk } => match sha {
                    Some(_) => (*chunk, b"status fixture".to_vec()),
                    None => (*root, b"status fixture".to_vec()),
                },
                TestMode::Delay(delay) => {
                    tokio::time::sleep(*delay).await;
                    match sha {
                        Some(sha) => (200, chunk_body(sha)),
                        None => (404, b"not found".to_vec()),
                    }
                }
                TestMode::Gate {
                    immediate,
                    release,
                    wake,
                } => match sha {
                    Some(sha) => {
                        if !immediate.contains(sha) {
                            while !release.load(Ordering::SeqCst) {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(100),
                                    wake.notified(),
                                )
                                .await;
                            }
                        }
                        (200, chunk_body(sha))
                    }
                    None => (404, b"not found".to_vec()),
                },
            };
            active.fetch_sub(1, Ordering::AcqRel);
            let header = format!(
                "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nCache-Control: no-store\r\n\r\n",
                reason_phrase(status),
                body.len()
            );
            if write_half.write_all(header.as_bytes()).await.is_err()
                || write_half.write_all(&body).await.is_err()
                || write_half.flush().await.is_err()
            {
                break;
            }
        }
    }

    fn ranked(server: &TestServer, latency_ms: u64) -> RankedHost {
        RankedHost {
            base_url: server.base_url.clone(),
            latency_ms,
        }
    }

    struct LoopbackFetch<'a> {
        working_directory: &'a Path,
        depot_id: &'a str,
        chunks: &'a [SteamChunk],
        hosts: Vec<RankedHost>,
        client: reqwest::Client,
        concurrency: usize,
    }

    async fn run_loopback<F>(
        request: LoopbackFetch<'_>,
        cancel: Option<&CancelFlag>,
        progress: &mut F,
    ) -> Result<super::PrefetchSummary, PrefetchError>
    where
        F: FnMut(&PrefetchProgress) + ?Sized,
    {
        let cache = mango_chunk_cache_directory(request.working_directory, request.depot_id);
        let scan = scan_cache(cache.clone(), request.chunks.to_vec()).await?;
        run_prefetch_scan(
            PrefetchRunContext {
                cache_directory: cache,
                depot_id: request.depot_id.to_owned(),
                ranked: &request.hosts,
                client: request.client,
                concurrency: request.concurrency,
            },
            scan,
            cancel,
            progress,
        )
        .await
    }

    fn sha(hex: &str) -> String {
        hex.repeat(40)
    }

    fn assert_no_temp_files(cache: &Path) {
        let temporary: Vec<_> = std::fs::read_dir(cache)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|entry| entry.file_name())
            .collect();
        assert!(
            temporary.is_empty(),
            "temporary chunks remained: {temporary:?}"
        );
    }

    #[test]
    fn manifest_json_deduplicates_chunks_and_rejects_conflicting_sizes() {
        let a = sha("a");
        let b = sha("b");
        let c = sha("c");
        let json = format!(
            r#"{{"files":[{{"chunks":[{{"sha":"{a}","cb_original":100,"cb_compressed":60}},{{"sha":"{b}","cb_original":200}}]}},{{"chunks":[{{"sha":"{}","cb_original":100}},{{"sha":"{c}","cb_original":300}}]}},{{"name":"directory"}}]}}"#,
            a.to_ascii_uppercase()
        );
        let plan = parse_manifest_chunks(json.as_bytes()).unwrap();
        assert_eq!(plan.chunks.len(), 3);
        assert_eq!(plan.total_bytes, 600);
        assert_eq!(plan.chunks[0].sha, a);
        assert_eq!(plan.chunks[0].compressed_bytes, Some(60));
        assert_eq!(plan.chunks[1].sha, b);
        assert_eq!(plan.chunks[2].sha, c);

        let conflict = format!(
            r#"{{"files":[{{"chunks":[{{"sha":"{a}","cb_original":100}},{{"sha":"{a}","cb_original":101}}]}}]}}"#
        );
        assert!(matches!(
            parse_manifest_chunks(conflict.as_bytes()),
            Err(super::ManifestChunkError::ConflictingChunkSize { .. })
        ));
        assert!(parse_manifest_chunks(br#"{"files":[]}"#).is_err());
        assert!(parse_manifest_chunks(br#"{"files":[{"chunks":[]}]}"#).is_err());
    }

    #[test]
    fn steam_directory_filter_and_mango_fallback_are_https_only() {
        let body = br#"{
          "response": {"servers": [
            {"type":"SteamCache","host":"cache1-dfw2.steamcontent.com","https_support":"mandatory"},
            {"type":"CDN","vhost":"cdn.example.com","https_support":"optional"},
            {"type":"SteamCache","host":"china.example.com","https_support":"mandatory","steam_china_only":true},
            {"type":"SteamCache","host":"auth.example.com","https_support":"mandatory","auth_required":true},
            {"type":"CDN","host":"plain.example.com","https_support":"none"},
            {"type":"CDN","host":"http://insecure.example.com","https_support":"mandatory"},
            {"type":"Other","host":"other.example.com","https_support":"mandatory"}
          ]}
        }"#;
        let hosts = parse_steam_directory(body).unwrap();
        assert_eq!(
            hosts,
            [
                "https://cache1-dfw2.steamcontent.com",
                "https://cdn.example.com"
            ]
        );
        assert!(STEAM_DIRECTORY_URL.starts_with("https://api.steampowered.com/"));
        assert_eq!(MANGO_FALLBACK_CDN_HOSTS.len(), 18);
        assert!(
            MANGO_FALLBACK_CDN_HOSTS
                .iter()
                .all(|host| host.starts_with("https://"))
        );
    }

    #[tokio::test]
    async fn host_probe_ranks_fast_edges_and_excludes_503_and_timeout() {
        let fast = start_server(TestMode::Healthy { barrier: None }).await;
        let medium = start_server(TestMode::Delay(Duration::from_millis(40))).await;
        let slow = start_server(TestMode::Delay(Duration::from_millis(350))).await;
        let unavailable = start_server(TestMode::FixedStatus {
            root: 503,
            chunk: 503,
        })
        .await;
        let client = build_cdn_client(Duration::from_secs(2)).unwrap();
        let ranked = rank_hosts(
            &client,
            vec![
                slow.base_url.clone(),
                unavailable.base_url.clone(),
                medium.base_url.clone(),
                fast.base_url.clone(),
            ],
            Duration::from_millis(120),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            ranked.iter().map(|host| &host.base_url).collect::<Vec<_>>(),
            vec![&fast.base_url, &medium.base_url]
        );
        assert!(ranked[0].latency_ms < ranked[1].latency_ms);
        assert!(!ranked.iter().any(|host| host.base_url == slow.base_url));
        assert!(
            !ranked
                .iter()
                .any(|host| host.base_url == unavailable.base_url)
        );
    }

    #[tokio::test]
    async fn prefetch_fails_over_from_503_host_and_quarantines_it() {
        let bad = start_server(TestMode::FixedStatus {
            root: 200,
            chunk: 503,
        })
        .await;
        let good = start_server(TestMode::Healthy { barrier: None }).await;
        let chunks: Vec<_> = ["1", "2", "3", "4"]
            .into_iter()
            .map(|digit| SteamChunk {
                sha: sha(digit),
                original_bytes: 100,
                compressed_bytes: None,
            })
            .collect();
        let temp = tempfile::tempdir().unwrap();
        let working = temp.path().join("mango-work");
        let client = build_cdn_client(Duration::from_secs(2)).unwrap();
        let mut progress = |_progress: &PrefetchProgress| {};
        let summary = run_loopback(
            LoopbackFetch {
                working_directory: &working,
                depot_id: "230411",
                chunks: &chunks,
                hosts: vec![ranked(&bad, 1), ranked(&good, 50)],
                client,
                concurrency: 4,
            },
            None,
            &mut progress,
        )
        .await
        .expect("healthy alternate completes every chunk");
        assert_eq!(summary.chunks_downloaded, 4);
        assert!((1..=4).contains(&summary.hosts[0].failures));
        assert!(summary.hosts[0].quarantined);
        assert_eq!(summary.hosts[1].successes, 4);
        assert_eq!(summary.hosts[1].failures, 0);
        assert_eq!(bad.take_requests().len() as u64, summary.hosts[0].failures);
        assert_eq!(good.take_requests().len(), 4);
        let cache = mango_chunk_cache_directory(&working, "230411");
        for chunk in &chunks {
            assert_eq!(
                std::fs::read(cache.join(&chunk.sha)).unwrap(),
                chunk_body(&chunk.sha)
            );
        }
        assert_no_temp_files(&cache);
    }

    #[tokio::test]
    async fn prefetch_fails_over_after_host_timeout() {
        let slow = start_server(TestMode::Delay(Duration::from_millis(300))).await;
        let good = start_server(TestMode::Healthy { barrier: None }).await;
        let chunks: Vec<_> = ["5", "6"]
            .into_iter()
            .map(|digit| SteamChunk {
                sha: sha(digit),
                original_bytes: 90,
                compressed_bytes: None,
            })
            .collect();
        let temp = tempfile::tempdir().unwrap();
        let working = temp.path().join("mango-work");
        let client = build_cdn_client(Duration::from_millis(80)).unwrap();
        let mut progress = |_progress: &PrefetchProgress| {};
        let summary = tokio::time::timeout(
            Duration::from_secs(3),
            run_loopback(
                LoopbackFetch {
                    working_directory: &working,
                    depot_id: "230411",
                    chunks: &chunks,
                    hosts: vec![ranked(&slow, 1), ranked(&good, 20)],
                    client,
                    concurrency: 2,
                },
                None,
                &mut progress,
            ),
        )
        .await
        .expect("timeout is bounded")
        .expect("alternate host succeeds");
        assert_eq!(summary.chunks_downloaded, 2);
        assert!(summary.hosts[0].failures >= 1);
        assert!(summary.hosts[0].quarantined);
        assert_eq!(summary.hosts[1].successes, 2);
        let cache = mango_chunk_cache_directory(&working, "230411");
        for chunk in &chunks {
            assert_eq!(
                std::fs::read(cache.join(&chunk.sha)).unwrap(),
                chunk_body(&chunk.sha)
            );
        }
        assert_no_temp_files(&cache);
    }

    #[tokio::test]
    async fn loopback_parallel_fetch_skips_nonempty_cache_and_rewrites_empty_chunks() {
        let a = sha("a");
        let b = sha("b");
        let c = sha("c");
        let d = sha("d");
        let manifest = format!(
            r#"{{"files":[{{"chunks":[{{"sha":"{a}","cb_original":100}},{{"sha":"{b}","cb_original":200}},{{"sha":"{a}","cb_original":100}}]}},{{"chunks":[{{"sha":"{c}","cb_original":300}},{{"sha":"{d}","cb_original":400}}]}}]}}"#
        );
        let plan = parse_manifest_chunks(manifest.as_bytes()).unwrap();
        assert_eq!(plan.chunks.len(), 4);
        assert_eq!(plan.total_bytes, 1000);
        let temp = tempfile::tempdir().unwrap();
        let working = temp.path().join("mango-work");
        let cache = mango_chunk_cache_directory(&working, "230411");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join(&b), b"already-cached").unwrap();
        std::fs::write(cache.join(&c), b"").unwrap();

        let server = start_server(TestMode::Healthy {
            barrier: Some(Arc::new(Barrier::new(3))),
        })
        .await;
        let client = build_cdn_client(Duration::from_secs(2)).unwrap();
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let snapshots_for_callback = Arc::clone(&snapshots);
        let mut progress = move |snapshot: &PrefetchProgress| {
            snapshots_for_callback
                .lock()
                .unwrap()
                .push(snapshot.clone());
        };
        let summary = tokio::time::timeout(
            Duration::from_secs(5),
            run_loopback(
                LoopbackFetch {
                    working_directory: &working,
                    depot_id: "230411",
                    chunks: &plan.chunks,
                    hosts: vec![ranked(&server, 5)],
                    client,
                    concurrency: 4,
                },
                None,
                &mut progress,
            ),
        )
        .await
        .expect("all three missing chunks must run concurrently")
        .expect("parallel loopback prefetch");
        assert_eq!(summary.chunks_cached, 1);
        assert_eq!(summary.chunks_downloaded, 3);
        assert_eq!(summary.bytes_done, 1000);
        assert_eq!(summary.bytes_total, 1000);
        assert_eq!(
            summary.wire_bytes,
            [
                chunk_body(&a).len(),
                chunk_body(&c).len(),
                chunk_body(&d).len()
            ]
            .into_iter()
            .sum::<usize>() as u64
        );
        let snapshots = snapshots.lock().unwrap();
        assert_eq!(snapshots.first().unwrap().chunks_done, 1);
        assert_eq!(snapshots.first().unwrap().bytes_done, 200);
        assert_eq!(snapshots.first().unwrap().cached_chunks, 1);
        assert_eq!(snapshots.last().unwrap().chunks_done, 4);
        assert_eq!(snapshots.last().unwrap().downloaded_chunks, 3);
        assert_eq!(snapshots.last().unwrap().bytes_done, 1000);
        let observed_parallelism = server.max_active.load(Ordering::Acquire);
        assert!(
            observed_parallelism >= 3,
            "max active requests was {observed_parallelism}, requests were {:?}",
            server.requests.lock().unwrap()
        );

        let mut requested: Vec<String> = server
            .take_requests()
            .into_iter()
            .map(|path| chunk_sha(&path).unwrap().to_owned())
            .collect();
        requested.sort();
        let mut expected = vec![a.clone(), c.clone(), d.clone()];
        expected.sort();
        assert_eq!(requested, expected);
        assert_eq!(std::fs::read(cache.join(&a)).unwrap(), chunk_body(&a));
        assert_eq!(std::fs::read(cache.join(&b)).unwrap(), b"already-cached");
        assert_eq!(std::fs::read(cache.join(&c)).unwrap(), chunk_body(&c));
        assert_eq!(std::fs::read(cache.join(&d)).unwrap(), chunk_body(&d));
        assert_no_temp_files(&cache);
    }

    #[tokio::test]
    async fn cancellation_retains_completed_chunks_and_resume_skips_them() {
        let chunks: Vec<_> = (0..8_u64)
            .map(|index| SteamChunk {
                sha: format!("{index:040x}"),
                original_bytes: 100 + index,
                compressed_bytes: None,
            })
            .collect();
        let immediate: HashSet<String> =
            chunks[..2].iter().map(|chunk| chunk.sha.clone()).collect();
        let release = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Notify::new());
        let server = start_server(TestMode::Gate {
            immediate,
            release: Arc::clone(&release),
            wake: Arc::clone(&wake),
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let working = temp.path().join("mango-work");
        let cache = mango_chunk_cache_directory(&working, "230411");
        let client = build_cdn_client(Duration::from_secs(2)).unwrap();
        let cancel = CancelFlag::new();
        let mut progress = |snapshot: &PrefetchProgress| {
            if snapshot.chunks_done == 2 {
                cancel.request();
            }
        };
        let cancelled = tokio::time::timeout(
            Duration::from_secs(5),
            run_loopback(
                LoopbackFetch {
                    working_directory: &working,
                    depot_id: "230411",
                    chunks: &chunks,
                    hosts: vec![ranked(&server, 5)],
                    client: client.clone(),
                    concurrency: 2,
                },
                Some(&cancel),
                &mut progress,
            ),
        )
        .await
        .expect("cancellation is prompt")
        .expect_err("cancelled prefetch");
        assert!(cancelled.is_cancelled());
        let first_requests: HashSet<String> = server
            .take_requests()
            .into_iter()
            .filter_map(|path| chunk_sha(&path).map(str::to_owned))
            .collect();
        for chunk in &chunks[..2] {
            assert!(first_requests.contains(&chunk.sha));
            assert_eq!(
                std::fs::read(cache.join(&chunk.sha)).unwrap(),
                chunk_body(&chunk.sha)
            );
        }
        for chunk in &chunks[2..] {
            assert!(!cache.join(&chunk.sha).exists());
        }
        assert_no_temp_files(&cache);

        release.store(true, Ordering::SeqCst);
        wake.notify_waiters();
        let mut resumed_progress = |_snapshot: &PrefetchProgress| {};
        let summary = tokio::time::timeout(
            Duration::from_secs(5),
            run_loopback(
                LoopbackFetch {
                    working_directory: &working,
                    depot_id: "230411",
                    chunks: &chunks,
                    hosts: vec![ranked(&server, 5)],
                    client,
                    concurrency: 2,
                },
                None,
                &mut resumed_progress,
            ),
        )
        .await
        .expect("resume completes")
        .expect("resume succeeds");
        assert_eq!(summary.chunks_cached, 2);
        assert_eq!(summary.chunks_downloaded, 6);
        let second_requests: HashSet<String> = server
            .take_requests()
            .into_iter()
            .filter_map(|path| chunk_sha(&path).map(str::to_owned))
            .collect();
        assert_eq!(second_requests.len(), 6);
        assert!(
            chunks[..2]
                .iter()
                .all(|chunk| !second_requests.contains(&chunk.sha))
        );
        for chunk in &chunks {
            assert_eq!(
                std::fs::read(cache.join(&chunk.sha)).unwrap(),
                chunk_body(&chunk.sha)
            );
        }
        assert_no_temp_files(&cache);
    }

    #[tokio::test]
    async fn probe_returns_reachable_loopback_hosts_and_fallback_is_https_only() {
        let fast = start_server(TestMode::Healthy { barrier: None }).await;
        let client = build_cdn_client(Duration::from_secs(2)).unwrap();
        let ranked = rank_hosts(
            &client,
            vec![fast.base_url.clone()],
            Duration::from_millis(200),
            None,
        )
        .await
        .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].base_url, fast.base_url);
        assert!(discover_hosts_has_fallback_source());
    }

    fn discover_hosts_has_fallback_source() -> bool {
        MANGO_FALLBACK_CDN_HOSTS.iter().all(|host| {
            let parsed = reqwest::Url::parse(host).unwrap();
            parsed.scheme() == "https"
        })
    }
}
