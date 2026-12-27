//! Bounded, cancelable public-file downloads from Mega.
//!
//! Mega file links carry the decryption key in the URL fragment. The fragment
//! never reaches the API: OpenWF derives the AES-128 key and CTR IV locally,
//! asks the public API for the direct download URL, then decrypts the streamed
//! bytes into a private temporary file before any archive inspection or
//! extraction. Integrity is enforced with the pinned caller-supplied SHA-1.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use reqwest::{Client, Response, Url};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::cancel::CancelFlag;
use crate::http_limits::read_response_text;

pub(crate) const MEGA_API_URL: &str = "https://g.api.mega.co.nz/cs";
const MEGA_API_BODY_LIMIT: usize = 64 * 1024;
/// The pinned 2015 Tools archive is about 36 MiB; cap any Mega response well
/// below that ceiling's next order of magnitude while bounding memory/disk use.
const MAX_MEGA_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// Update patches are multi-gigabyte archives. Keep a separate bounded ceiling
/// for them so the intentional Tools cap stays intact.
const MAX_PATCH_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const PATCH_PARALLEL_THRESHOLD: u64 = 16 * 1024 * 1024;
const PATCH_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const PATCH_WORKERS: usize = 6;
const PATCH_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MegaFileLink {
    pub(crate) id: String,
    pub(crate) key: [u8; 16],
    pub(crate) iv: [u8; 16],
}

impl MegaFileLink {
    /// Parse `https://mega.nz/file/<id>#<url-safe-base64-key>` and derive the
    /// 16-byte AES-128 key and 16-byte CTR IV without contacting the network.
    pub(crate) fn parse(input: &str) -> Result<Self, String> {
        let url = Url::parse(input.trim()).map_err(|error| format!("Mega link URL: {error}"))?;
        if url.scheme() != "https"
            || url.host_str() != Some("mega.nz")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
        {
            return Err(
                "Mega links must use https://mega.nz/file/<id>#<key> without credentials or query parameters."
                    .to_owned(),
            );
        }
        let path = url.path().strip_prefix("/file/").unwrap_or_default();
        if path.is_empty()
            || path.contains('/')
            || !path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("Mega link does not contain a valid public file ID.".to_owned());
        }
        let fragment = url
            .fragment()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Mega link is missing its decryption key fragment.".to_owned())?;
        let decoded = URL_SAFE_NO_PAD
            .decode(fragment)
            .map_err(|_| "Mega link key must be URL-safe base64 without padding.".to_owned())?;
        let bytes: [u8; 32] = decoded
            .try_into()
            .map_err(|_| "Mega link key must decode to exactly 32 bytes.".to_owned())?;
        let mut key = [0_u8; 16];
        for (index, output) in key.iter_mut().enumerate() {
            *output = bytes[index] ^ bytes[index + 16];
        }
        let mut iv = [0_u8; 16];
        iv[..8].copy_from_slice(&bytes[16..24]);
        Ok(Self {
            id: path.to_owned(),
            key,
            iv,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MegaDownloadSummary {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha1: String,
}

#[derive(Debug, Clone)]
pub struct MegaDownloadError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl MegaDownloadError {
    fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == "mega_download_cancelled"
    }
}

impl fmt::Display for MegaDownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for MegaDownloadError {}

fn cancelled() -> MegaDownloadError {
    MegaDownloadError::new(
        "mega_download_cancelled",
        "Mega download was cancelled.",
        true,
    )
}

fn validate_expected_sha1(expected: &str) -> Result<(), MegaDownloadError> {
    if expected.len() != 40
        || !expected
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(MegaDownloadError::new(
            "mega_sha1_invalid",
            "Expected Tools archive SHA-1 must be 40 lowercase hexadecimal characters.",
            false,
        ));
    }
    Ok(())
}

fn validate_direct_download_url(value: &str) -> Result<Url, MegaDownloadError> {
    let url = Url::parse(value).map_err(|error| {
        MegaDownloadError::new(
            "mega_api_invalid",
            format!("Mega API returned an invalid download URL: {error}"),
            false,
        )
    })?;
    let loopback_trial =
        cfg!(test) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (url.scheme() != "https" && !loopback_trial)
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(MegaDownloadError::new(
            "mega_api_invalid",
            "Mega API returned a download URL that is not a direct HTTPS file URL.",
            false,
        ));
    }
    Ok(url)
}

fn validate_api_url(value: &str) -> Result<Url, MegaDownloadError> {
    let url = Url::parse(value).map_err(|error| {
        MegaDownloadError::new(
            "mega_api_invalid",
            format!("Mega API endpoint URL: {error}"),
            false,
        )
    })?;
    let production_endpoint = value == MEGA_API_URL;
    let loopback_trial =
        cfg!(test) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if !production_endpoint && !loopback_trial {
        return Err(MegaDownloadError::new(
            "mega_api_invalid",
            "Mega API endpoint must be the pinned HTTPS service.",
            false,
        ));
    }
    Ok(url)
}

fn validate_mega_size(size: u64) -> Result<u64, MegaDownloadError> {
    if size == 0 {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            "Mega response did not contain a positive file size.",
            false,
        ));
    }
    if size > MAX_MEGA_DOWNLOAD_BYTES {
        return Err(MegaDownloadError::new(
            "mega_size_limit",
            format!(
                "Mega offered a {size}-byte file, above the {MAX_MEGA_DOWNLOAD_BYTES}-byte Tools archive ceiling."
            ),
            false,
        ));
    }
    Ok(size)
}

fn redirect_target_is_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn mega_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many Mega download redirects");
        }
        if !redirect_target_is_allowed(attempt.url()) {
            return attempt.error("Mega download redirect must stay on an absolute HTTPS URL");
        }
        attempt.follow()
    })
}

async fn send_request(
    builder: reqwest::RequestBuilder,
    cancel: Option<&CancelFlag>,
) -> Result<Response, MegaDownloadError> {
    let response = if let Some(flag) = cancel {
        tokio::select! {
            biased;
            () = flag.requested() => return Err(cancelled()),
            response = builder.send() => response,
        }
    } else {
        builder.send().await
    };
    response.map_err(|error| {
        MegaDownloadError::new(
            "mega_download_network",
            format!("Could not reach Mega: {error}"),
            true,
        )
    })
}

fn status_error(status: reqwest::StatusCode, context: &str) -> MegaDownloadError {
    if status.as_u16() == 509 {
        return MegaDownloadError::new(
            "mega_bandwidth_limit",
            format!("{context} answered HTTP 509 (Mega bandwidth or transfer quota limit)."),
            false,
        );
    }
    let retryable = status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status.is_server_error();
    MegaDownloadError::new(
        "mega_download_http",
        format!("{context} answered HTTP {}.", status.as_u16()),
        retryable,
    )
}

fn api_error_code(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_array()?.first()?.as_i64())
        .filter(|code| *code < 0)
}

/// Resolve the direct download URL and declared plaintext size.
async fn request_file_descriptor(
    client: &Client,
    api_url: &Url,
    link: &MegaFileLink,
    cancel: Option<&CancelFlag>,
) -> Result<(Url, u64), MegaDownloadError> {
    let query = json!([{"a": "g", "g": 1, "ssl": 2, "p": link.id}]);
    let mut response = send_request(
        client
            .post(api_url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(query.to_string()),
        cancel,
    )
    .await?;
    if !response.status().is_success() {
        return Err(status_error(response.status(), "Mega API"));
    }
    let text = read_response_text(&mut response, MEGA_API_BODY_LIMIT)
        .await
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_api_invalid",
                format!("Mega API response was invalid: {error}"),
                error.to_string().contains("read failed"),
            )
        })?;
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        MegaDownloadError::new(
            "mega_api_invalid",
            format!("Mega API did not return JSON: {error}"),
            false,
        )
    })?;
    if let Some(code) = api_error_code(&value) {
        return Err(MegaDownloadError::new(
            "mega_api_rejected",
            format!("Mega rejected the public file request (API error {code})."),
            code == -3,
        ));
    }
    let info = value
        .as_array()
        .and_then(|items| items.first())
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MegaDownloadError::new(
                "mega_api_invalid",
                "Mega API response did not contain a file descriptor.",
                false,
            )
        })?;
    let download_url = info
        .get("g")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MegaDownloadError::new(
                "mega_api_invalid",
                "Mega API response did not contain a direct download URL.",
                false,
            )
        })
        .and_then(validate_direct_download_url)?;
    let size = info
        .get("s")
        .and_then(Value::as_u64)
        .filter(|size| *size > 0)
        .ok_or_else(|| {
            MegaDownloadError::new(
                "mega_api_invalid",
                "Mega API response did not contain a positive file size.",
                false,
            )
        })?;
    Ok((download_url, size))
}

/// Resolve the Tools bundle download URL and size under the Tools cap.
async fn request_download_info(
    client: &Client,
    api_url: &Url,
    link: &MegaFileLink,
    cancel: Option<&CancelFlag>,
) -> Result<(Url, u64), MegaDownloadError> {
    let (download_url, size) = request_file_descriptor(client, api_url, link, cancel).await?;
    let size = validate_mega_size(size)?;
    Ok((download_url, size))
}

/// Resolve an update-patch download URL and size under the patch ceiling.
async fn request_patch_download_info(
    client: &Client,
    api_url: &Url,
    link: &MegaFileLink,
    cancel: Option<&CancelFlag>,
) -> Result<(Url, u64), MegaDownloadError> {
    let (download_url, size) = request_file_descriptor(client, api_url, link, cancel).await?;
    let size = validate_patch_size(size)?;
    Ok((download_url, size))
}

async fn download_and_decrypt<F>(
    client: &Client,
    download_url: &Url,
    link: &MegaFileLink,
    expected_size: u64,
    temporary_path: &Path,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
) -> Result<(u64, String), MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    validate_mega_size(expected_size)?;
    let mut response = send_request(client.get(download_url.clone()), cancel).await?;
    if !response.status().is_success() {
        return Err(status_error(response.status(), "Mega download"));
    }
    if let Some(declared) = response.content_length()
        && declared != expected_size
    {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            format!(
                "Mega declared {declared} download bytes, but the API expected {expected_size}."
            ),
            false,
        ));
    }
    if let Some(parent) = temporary_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not create the Mega temporary folder: {error}"),
                true,
            )
        })?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary_path)
        .await
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!(
                    "Could not create the temporary Mega download {}: {error}",
                    temporary_path.display()
                ),
                false,
            )
        })?;
    let mut cipher = Ctr128BE::<Aes128>::new((&link.key).into(), (&link.iv).into());
    let mut hasher = Sha1::new();
    let mut received = 0_u64;
    progress(0, expected_size);
    let write_result: Result<(), MegaDownloadError> = async {
        loop {
            let next = if let Some(flag) = cancel {
                tokio::select! {
                    biased;
                    () = flag.requested() => return Err(cancelled()),
                    next = response.chunk() => next,
                }
            } else {
                response.chunk().await
            };
            let Some(chunk) = next.map_err(|error| {
                MegaDownloadError::new(
                    "mega_download_network",
                    format!(
                        "Mega interrupted the download after {received} of {expected_size} bytes: {error}"
                    ),
                    true,
                )
            })?
            else {
                break;
            };
            let next_received = received.saturating_add(chunk.len() as u64);
            if next_received > expected_size {
                return Err(MegaDownloadError::new(
                    "mega_size_mismatch",
                    format!(
                        "Mega sent more than the expected {expected_size} download bytes."
                    ),
                    false,
                ));
            }
            let mut plaintext = chunk.to_vec();
            cipher.apply_keystream(&mut plaintext);
            hasher.update(&plaintext);
            file.write_all(&plaintext).await.map_err(|error| {
                MegaDownloadError::new(
                    "mega_io_failed",
                    format!("Could not write the temporary Mega download: {error}"),
                    true,
                )
            })?;
            received = next_received;
            progress(received, expected_size);
        }
        file.flush().await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not flush the temporary Mega download: {error}"),
                true,
            )
        })?;
        file.sync_data().await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not sync the temporary Mega download: {error}"),
                true,
            )
        })?;
        if received != expected_size {
            return Err(MegaDownloadError::new(
                "mega_size_mismatch",
                format!(
                    "Mega download ended at {received} bytes; expected {expected_size}."
                ),
                true,
            ));
        }
        if cancel.is_some_and(CancelFlag::is_requested) {
            return Err(cancelled());
        }
        Ok(())
    }
    .await;
    drop(file);
    if let Err(error) = write_result {
        let _ = tokio::fs::remove_file(temporary_path).await;
        return Err(error);
    }
    Ok((received, format!("{:x}", hasher.finalize())))
}

/// Download one public Mega file to a private temporary path and verify its
/// pinned plaintext SHA-1. The caller owns promotion and extraction of the
/// returned verified temporary archive.
pub(crate) async fn download_public_file<F>(
    mega_url: &str,
    temporary_path: &Path,
    expected_sha1: &str,
    cancel: Option<&CancelFlag>,
    progress: F,
) -> Result<MegaDownloadSummary, MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    download_from_api(
        mega_url,
        MEGA_API_URL,
        temporary_path,
        expected_sha1,
        cancel,
        progress,
    )
    .await
}

async fn download_from_api<F>(
    mega_url: &str,
    api_url: &str,
    temporary_path: &Path,
    expected_sha1: &str,
    cancel: Option<&CancelFlag>,
    mut progress: F,
) -> Result<MegaDownloadSummary, MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    let link = MegaFileLink::parse(mega_url)
        .map_err(|message| MegaDownloadError::new("mega_link_invalid", message, false))?;
    validate_expected_sha1(expected_sha1)?;
    let api_url = validate_api_url(api_url)?;
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let client = build_mega_client()?;
    let (download_url, expected_size) =
        request_download_info(&client, &api_url, &link, cancel).await?;
    let (bytes, actual_sha1) = download_and_decrypt(
        &client,
        &download_url,
        &link,
        expected_size,
        temporary_path,
        cancel,
        &mut progress,
    )
    .await?;
    if actual_sha1 != expected_sha1 {
        let _ = tokio::fs::remove_file(temporary_path).await;
        return Err(MegaDownloadError::new(
            "mega_sha1_mismatch",
            format!(
                "The Mega Tools download did not match its pinned SHA-1 (expected {expected_sha1}, got {actual_sha1})."
            ),
            false,
        ));
    }
    progress(bytes, expected_size);
    Ok(MegaDownloadSummary {
        path: temporary_path.to_path_buf(),
        bytes,
        sha1: actual_sha1,
    })
}

fn build_mega_client() -> Result<Client, MegaDownloadError> {
    Client::builder()
        .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .redirect(mega_redirect_policy())
        .build()
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_network_init",
                format!("Could not initialize the Mega client: {error}"),
                true,
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MegaPatchDownloadSummary {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

fn validate_patch_size(size: u64) -> Result<u64, MegaDownloadError> {
    if size == 0 {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            "Mega response did not contain a positive file size.",
            false,
        ));
    }
    if size > MAX_PATCH_DOWNLOAD_BYTES {
        return Err(MegaDownloadError::new(
            "mega_size_limit",
            format!(
                "Mega offered a {size}-byte update patch, above the {MAX_PATCH_DOWNLOAD_BYTES}-byte patch ceiling."
            ),
            false,
        ));
    }
    Ok(size)
}

fn patch_temporary_path(destination: &Path) -> Result<PathBuf, MegaDownloadError> {
    if !crate::download::absolute_windows_path(destination) {
        return Err(MegaDownloadError::new(
            "mega_destination_invalid",
            "Mega patch destination must be an absolute Windows path without parent traversal.",
            false,
        ));
    }
    let filename = destination
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            MegaDownloadError::new(
                "mega_destination_invalid",
                "Mega patch destination filename is invalid.",
                false,
            )
        })?;
    Ok(destination.with_file_name(format!("{filename}.mega.part")))
}

fn is_safe_regular_file(path: &Path, metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_file() && !crate::file_ops::is_forbidden_link_reparse(path, metadata)
}

fn ensure_safe_patch_directory(directory: &Path) -> Result<(), MegaDownloadError> {
    for ancestor in directory.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if !metadata.file_type().is_dir()
                    || crate::file_ops::is_forbidden_link_reparse(ancestor, &metadata)
                {
                    return Err(MegaDownloadError::new(
                        "mega_destination_invalid",
                        format!(
                            "Mega patch folder is not a safe regular directory: {}",
                            ancestor.display()
                        ),
                        false,
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(MegaDownloadError::new(
                    "mega_destination_invalid",
                    format!(
                        "Could not inspect Mega patch folder {}: {error}",
                        ancestor.display()
                    ),
                    false,
                ));
            }
        }
    }
    fs::create_dir_all(directory).map_err(|error| {
        MegaDownloadError::new(
            "mega_io_failed",
            format!(
                "Could not create the Mega patch folder {}: {error}",
                directory.display()
            ),
            true,
        )
    })?;
    let metadata = fs::symlink_metadata(directory).map_err(|error| {
        MegaDownloadError::new(
            "mega_destination_invalid",
            format!(
                "Could not inspect Mega patch folder {}: {error}",
                directory.display()
            ),
            false,
        )
    })?;
    if !metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(directory, &metadata)
    {
        return Err(MegaDownloadError::new(
            "mega_destination_invalid",
            format!(
                "Mega patch folder is not a safe regular directory: {}",
                directory.display()
            ),
            false,
        ));
    }
    Ok(())
}

fn validate_patch_destination_file(destination: &Path) -> Result<(), MegaDownloadError> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if is_safe_regular_file(destination, &metadata) => Ok(()),
        Ok(_) => Err(MegaDownloadError::new(
            "mega_destination_invalid",
            format!(
                "Mega patch destination exists but is not a regular file: {}",
                destination.display()
            ),
            false,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(MegaDownloadError::new(
            "mega_io_failed",
            format!(
                "Could not inspect Mega patch destination {}: {error}",
                destination.display()
            ),
            true,
        )),
    }
}

struct PatchTemporaryGuard {
    path: PathBuf,
    armed: bool,
}

impl PatchTemporaryGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PatchTemporaryGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn prepare_patch_temporary(
    destination: &Path,
    preallocate: Option<u64>,
) -> Result<PatchTemporaryGuard, MegaDownloadError> {
    let temporary = patch_temporary_path(destination)?;
    let parent = destination.parent().ok_or_else(|| {
        MegaDownloadError::new(
            "mega_destination_invalid",
            "Mega patch destination has no parent folder.",
            false,
        )
    })?;
    ensure_safe_patch_directory(parent)?;
    validate_patch_destination_file(destination)?;
    match fs::symlink_metadata(&temporary) {
        Ok(metadata) if is_safe_regular_file(&temporary, &metadata) => {
            fs::remove_file(&temporary).map_err(|error| {
                MegaDownloadError::new(
                    "mega_io_failed",
                    format!(
                        "Could not remove the stale Mega temporary patch {}: {error}",
                        temporary.display()
                    ),
                    true,
                )
            })?;
        }
        Ok(_) => {
            return Err(MegaDownloadError::new(
                "mega_destination_invalid",
                format!(
                    "Mega temporary patch path exists but is not a regular file: {}",
                    temporary.display()
                ),
                false,
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(MegaDownloadError::new(
                "mega_io_failed",
                format!(
                    "Could not inspect Mega temporary patch path {}: {error}",
                    temporary.display()
                ),
                true,
            ));
        }
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!(
                    "Could not create the temporary Mega patch {}: {error}",
                    temporary.display()
                ),
                false,
            )
        })?;
    if let Some(total) = preallocate
        && let Err(error) = file.set_len(total)
    {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(MegaDownloadError::new(
            "mega_io_failed",
            format!("Could not preallocate the temporary Mega patch: {error}"),
            true,
        ));
    }
    drop(file);
    Ok(PatchTemporaryGuard::new(temporary))
}

/// Best-effort safe cleanup used by callers after a failed Mega attempt.
pub(crate) fn cleanup_patch_temporary(destination: &Path) -> Result<(), MegaDownloadError> {
    let Ok(temporary) = patch_temporary_path(destination) else {
        return Ok(());
    };
    match fs::symlink_metadata(&temporary) {
        Ok(metadata) if is_safe_regular_file(&temporary, &metadata) => fs::remove_file(&temporary)
            .map_err(|error| {
                MegaDownloadError::new(
                    "mega_io_failed",
                    format!(
                        "Could not remove the Mega temporary patch {}: {error}",
                        temporary.display()
                    ),
                    true,
                )
            }),
        Ok(_) => Err(MegaDownloadError::new(
            "mega_destination_invalid",
            format!(
                "Refusing to remove a non-regular Mega temporary patch path: {}",
                temporary.display()
            ),
            false,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(MegaDownloadError::new(
            "mega_io_failed",
            format!(
                "Could not inspect Mega temporary patch {}: {error}",
                temporary.display()
            ),
            true,
        )),
    }
}

async fn hash_patch_file(
    path: &Path,
    cancel: Option<&CancelFlag>,
) -> Result<String, MegaDownloadError> {
    let path = path.to_path_buf();
    let flag = cancel.cloned();
    tokio::task::spawn_blocking(move || {
        let result = crate::file_ops::sha256_file_with_hook(&path, |_| {
            if flag.as_ref().is_some_and(CancelFlag::is_requested) {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Mega patch verification was cancelled.",
                ))
            } else {
                Ok(())
            }
        });
        match result {
            Ok(sha256) => Ok(sha256),
            Err(_error) if flag.as_ref().is_some_and(CancelFlag::is_requested) => Err(cancelled()),
            Err(error) => Err(MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not hash the temporary Mega patch: {error}"),
                true,
            )),
        }
    })
    .await
    .map_err(|error| {
        MegaDownloadError::new(
            "mega_download_worker",
            format!("Mega patch hashing worker stopped unexpectedly: {error}"),
            true,
        )
    })?
}

async fn verify_hash_and_commit_patch(
    destination: &Path,
    temporary: &Path,
    declared_size: u64,
    cancel: Option<&CancelFlag>,
) -> Result<String, MegaDownloadError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let metadata = fs::symlink_metadata(temporary).map_err(|error| {
        MegaDownloadError::new(
            "mega_io_failed",
            format!(
                "Could not inspect the temporary Mega patch {}: {error}",
                temporary.display()
            ),
            true,
        )
    })?;
    if !is_safe_regular_file(temporary, &metadata) {
        return Err(MegaDownloadError::new(
            "mega_destination_invalid",
            "The temporary Mega patch is not a safe regular file.",
            false,
        ));
    }
    if metadata.len() != declared_size {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            format!(
                "Mega temporary patch is {} bytes after download; expected {declared_size}.",
                metadata.len()
            ),
            true,
        ));
    }
    let sha256 = hash_patch_file(temporary, cancel).await?;
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let final_metadata = fs::symlink_metadata(temporary).map_err(|error| {
        MegaDownloadError::new(
            "mega_io_failed",
            format!("Could not recheck the temporary Mega patch: {error}"),
            true,
        )
    })?;
    if !is_safe_regular_file(temporary, &final_metadata) || final_metadata.len() != declared_size {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            format!(
                "Mega temporary patch changed while it was being verified; expected {declared_size} bytes."
            ),
            true,
        ));
    }
    let parent = destination.parent().ok_or_else(|| {
        MegaDownloadError::new(
            "mega_destination_invalid",
            "Mega patch destination has no parent folder.",
            false,
        )
    })?;
    ensure_safe_patch_directory(parent)?;
    validate_patch_destination_file(destination)?;
    crate::file_ops::replace_file(temporary, destination).map_err(|error| {
        MegaDownloadError::new(
            "mega_io_failed",
            format!(
                "Could not commit the verified Mega patch to {}: {error}",
                destination.display()
            ),
            true,
        )
    })?;
    Ok(sha256)
}

fn patch_range_url(download_url: &Url, start: u64, end: u64) -> Result<Url, MegaDownloadError> {
    let mut ranged = download_url.clone();
    let suffix = format!("{}/{start}-{end}", ranged.path().trim_end_matches('/'),);
    ranged.set_path(&suffix);
    Ok(ranged)
}

async fn wait_for_cancel(cancel: Option<&CancelFlag>) {
    match cancel {
        Some(flag) => flag.requested().await,
        None => std::future::pending::<()>().await,
    }
}

async fn download_and_decrypt_patch_single<F>(
    client: &Client,
    download_url: &Url,
    link: &MegaFileLink,
    expected_size: u64,
    temporary_path: &Path,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
) -> Result<(), MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let mut response = send_request(client.get(download_url.clone()), cancel).await?;
    if !response.status().is_success() {
        return Err(status_error(response.status(), "Mega download"));
    }
    if let Some(declared) = response.content_length()
        && declared != expected_size
    {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            format!(
                "Mega declared {declared} download bytes, but the API expected {expected_size}."
            ),
            false,
        ));
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(temporary_path)
        .await
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not open the temporary Mega patch: {error}"),
                true,
            )
        })?;
    let mut cipher = Ctr128BE::<Aes128>::new((&link.key).into(), (&link.iv).into());
    let mut received = 0_u64;
    let mut last_emit = Instant::now();
    let mut last_emitted = 0_u64;
    progress(0, expected_size);
    let write_result: Result<(), MegaDownloadError> = async {
        loop {
            let next = if let Some(flag) = cancel {
                tokio::select! {
                    biased;
                    () = flag.requested() => return Err(cancelled()),
                    next = response.chunk() => next,
                }
            } else {
                response.chunk().await
            };
            let Some(chunk) = next.map_err(|error| {
                MegaDownloadError::new(
                    "mega_download_network",
                    format!(
                        "Mega interrupted the patch download after {received} of {expected_size} bytes: {error}"
                    ),
                    true,
                )
            })?
            else {
                break;
            };
            let next_received = received.saturating_add(chunk.len() as u64);
            if next_received > expected_size {
                return Err(MegaDownloadError::new(
                    "mega_size_mismatch",
                    format!(
                        "Mega sent more than the expected {expected_size} patch bytes."
                    ),
                    false,
                ));
            }
            let mut plaintext = chunk.to_vec();
            cipher.apply_keystream(&mut plaintext);
            file.write_all(&plaintext).await.map_err(|error| {
                MegaDownloadError::new(
                    "mega_io_failed",
                    format!("Could not write the temporary Mega patch: {error}"),
                    true,
                )
            })?;
            received = next_received;
            let now = Instant::now();
            if received == expected_size
                || now.saturating_duration_since(last_emit) >= PATCH_PROGRESS_INTERVAL
            {
                progress(received, expected_size);
                last_emit = now;
                last_emitted = received;
            }
        }
        file.flush().await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not flush the temporary Mega patch: {error}"),
                true,
            )
        })?;
        file.sync_data().await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not sync the temporary Mega patch: {error}"),
                true,
            )
        })?;
        if received != expected_size {
            return Err(MegaDownloadError::new(
                "mega_size_mismatch",
                format!(
                    "Mega patch download ended at {received} bytes; expected {expected_size}."
                ),
                true,
            ));
        }
        if cancel.is_some_and(CancelFlag::is_requested) {
            return Err(cancelled());
        }
        if last_emitted != expected_size {
            progress(expected_size, expected_size);
        }
        Ok(())
    }
    .await;
    drop(file);
    write_result
}

enum PatchRangeEvent {
    Bytes(u64),
    Failed(MegaDownloadError),
}

struct PatchRangeWorker {
    client: Client,
    download_url: Url,
    temporary_path: PathBuf,
    link: MegaFileLink,
    queue: Arc<Mutex<VecDeque<(u64, u64)>>>,
    events: mpsc::UnboundedSender<PatchRangeEvent>,
    cancel: Option<CancelFlag>,
}

impl PatchRangeWorker {
    async fn run(self) {
        let mut file = match tokio::fs::OpenOptions::new()
            .write(true)
            .open(&self.temporary_path)
            .await
        {
            Ok(file) => file,
            Err(error) => {
                let _ = self
                    .events
                    .send(PatchRangeEvent::Failed(MegaDownloadError::new(
                        "mega_io_failed",
                        format!("Could not open the preallocated Mega patch: {error}"),
                        true,
                    )));
                return;
            }
        };
        loop {
            let next = self
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pop_front();
            let Some((start, end)) = next else {
                break;
            };
            match self.fetch_chunk(&mut file, start, end).await {
                Ok(()) => {}
                Err(error) => {
                    let _ = self.events.send(PatchRangeEvent::Failed(error));
                    break;
                }
            }
        }
    }

    async fn fetch_chunk(
        &self,
        file: &mut tokio::fs::File,
        start: u64,
        end: u64,
    ) -> Result<(), MegaDownloadError> {
        if self.cancel.as_ref().is_some_and(CancelFlag::is_requested) {
            return Err(cancelled());
        }
        let expected_length = end.saturating_sub(start) + 1;
        let range_url = patch_range_url(&self.download_url, start, end)?;
        let mut response = send_request(self.client.get(range_url), self.cancel.as_ref()).await?;
        if !response.status().is_success() {
            return Err(status_error(response.status(), "Mega range download"));
        }
        if let Some(declared) = response.content_length()
            && declared != expected_length
        {
            return Err(MegaDownloadError::new(
                "mega_size_mismatch",
                format!(
                    "Mega range {start}-{end} declared {declared} bytes; expected {expected_length}."
                ),
                false,
            ));
        }
        file.seek(SeekFrom::Start(start)).await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not seek the temporary Mega patch to byte {start}: {error}"),
                true,
            )
        })?;
        let mut cipher = Ctr128BE::<Aes128>::new((&self.link.key).into(), (&self.link.iv).into());
        cipher.seek(start);
        let mut received = 0_u64;
        loop {
            let next = if let Some(flag) = self.cancel.as_ref() {
                tokio::select! {
                    biased;
                    () = flag.requested() => return Err(cancelled()),
                    next = response.chunk() => next,
                }
            } else {
                response.chunk().await
            };
            let Some(chunk) = next.map_err(|error| {
                MegaDownloadError::new(
                    "mega_download_network",
                    format!(
                        "Mega range {start}-{end} was interrupted after {received} of {expected_length} bytes: {error}"
                    ),
                    true,
                )
            })?
            else {
                break;
            };
            let next_received = received.saturating_add(chunk.len() as u64);
            if next_received > expected_length {
                return Err(MegaDownloadError::new(
                    "mega_size_mismatch",
                    format!(
                        "Mega range {start}-{end} sent more than the requested {expected_length} bytes."
                    ),
                    false,
                ));
            }
            let mut plaintext = chunk.to_vec();
            cipher.apply_keystream(&mut plaintext);
            file.write_all(&plaintext).await.map_err(|error| {
                MegaDownloadError::new(
                    "mega_io_failed",
                    format!("Could not write Mega range {start}-{end} at offset {start}: {error}"),
                    true,
                )
            })?;
            received = next_received;
            if self
                .events
                .send(PatchRangeEvent::Bytes(chunk.len() as u64))
                .is_err()
            {
                return Err(cancelled());
            }
        }
        file.flush().await.map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not flush Mega range {start}-{end}: {error}"),
                true,
            )
        })?;
        if received != expected_length {
            return Err(MegaDownloadError::new(
                "mega_download_network",
                format!(
                    "Mega range {start}-{end} ended at {received} bytes; expected {expected_length}."
                ),
                true,
            ));
        }
        Ok(())
    }
}

async fn abort_patch_workers(workers: &mut JoinSet<()>) {
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

async fn download_and_decrypt_patch_parallel<F>(
    client: &Client,
    download_url: &Url,
    link: &MegaFileLink,
    total_bytes: u64,
    temporary_path: &Path,
    cancel: Option<&CancelFlag>,
    progress: &mut F,
) -> Result<(), MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let chunk_count = usize::try_from(total_bytes.div_ceil(PATCH_CHUNK_SIZE)).map_err(|_| {
        MegaDownloadError::new(
            "mega_size_mismatch",
            "Mega update patch size cannot be represented by fixed-size chunks.",
            false,
        )
    })?;
    let mut queue = VecDeque::with_capacity(chunk_count);
    for index in 0..chunk_count {
        let start = index as u64 * PATCH_CHUNK_SIZE;
        let end = (start + PATCH_CHUNK_SIZE)
            .min(total_bytes)
            .saturating_sub(1);
        queue.push_back((start, end));
    }
    let queue = Arc::new(Mutex::new(queue));
    let (events, mut receiver) = mpsc::unbounded_channel();
    let worker_count = PATCH_WORKERS.min(chunk_count).max(1);
    let mut workers = JoinSet::new();
    for _ in 0..worker_count {
        workers.spawn(
            PatchRangeWorker {
                client: client.clone(),
                download_url: download_url.clone(),
                temporary_path: temporary_path.to_path_buf(),
                link: link.clone(),
                queue: Arc::clone(&queue),
                events: events.clone(),
                cancel: cancel.cloned(),
            }
            .run(),
        );
    }
    drop(events);
    progress(0, total_bytes);
    let mut done = 0_u64;
    let mut last_emit = Instant::now();
    let mut last_emitted = 0_u64;
    loop {
        tokio::select! {
            biased;
            () = wait_for_cancel(cancel) => {
                abort_patch_workers(&mut workers).await;
                return Err(cancelled());
            }
            event = receiver.recv() => {
                match event {
                    Some(PatchRangeEvent::Bytes(delta)) => {
                        done = done.saturating_add(delta);
                        let now = Instant::now();
                        if done == total_bytes
                            || now.saturating_duration_since(last_emit) >= PATCH_PROGRESS_INTERVAL
                        {
                            progress(done, total_bytes);
                            last_emit = now;
                            last_emitted = done;
                        }
                    }
                    Some(PatchRangeEvent::Failed(error)) => {
                        abort_patch_workers(&mut workers).await;
                        return Err(error);
                    }
                    None => break,
                }
            }
        }
    }
    while let Some(joined) = workers.join_next().await {
        if let Err(error) = joined {
            return Err(MegaDownloadError::new(
                "mega_download_worker",
                format!("Mega range worker stopped unexpectedly: {error}"),
                true,
            ));
        }
    }
    if done != total_bytes {
        return Err(MegaDownloadError::new(
            "mega_download_network",
            format!("Mega range workers finished after {done} of {total_bytes} patch bytes."),
            true,
        ));
    }
    if last_emitted != total_bytes {
        progress(total_bytes, total_bytes);
    }
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(temporary_path)
        .await
        .map_err(|error| {
            MegaDownloadError::new(
                "mega_io_failed",
                format!("Could not reopen the temporary Mega patch for sync: {error}"),
                true,
            )
        })?;
    file.sync_data().await.map_err(|error| {
        MegaDownloadError::new(
            "mega_io_failed",
            format!("Could not sync the temporary Mega patch: {error}"),
            true,
        )
    })?;
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    Ok(())
}

/// Download one public Mega update patch with parallel range workers for large
/// files, decrypt it locally with AES-128-CTR, verify its exact length, and
/// atomically publish the verified plaintext archive at `destination`.
pub(crate) async fn download_patch_archive<F>(
    mega_url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    cancel: Option<&CancelFlag>,
    progress: F,
) -> Result<MegaPatchDownloadSummary, MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    download_patch_archive_from_api(
        mega_url,
        MEGA_API_URL,
        destination,
        expected_size,
        cancel,
        progress,
    )
    .await
}

/// Same acquisition flow with an injectable API endpoint. Non-test callers
/// must use the pinned production endpoint; unit tests use a loopback server.
pub(crate) async fn download_patch_archive_from_api<F>(
    mega_url: &str,
    api_url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    cancel: Option<&CancelFlag>,
    mut progress: F,
) -> Result<MegaPatchDownloadSummary, MegaDownloadError>
where
    F: FnMut(u64, u64),
{
    let link = MegaFileLink::parse(mega_url)
        .map_err(|message| MegaDownloadError::new("mega_link_invalid", message, false))?;
    let _ = patch_temporary_path(destination)?;
    let api_url = validate_api_url(api_url)?;
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let client = build_mega_client()?;
    let (download_url, declared_size) =
        request_patch_download_info(&client, &api_url, &link, cancel).await?;
    if let Some(expected) = expected_size
        && expected != declared_size
    {
        return Err(MegaDownloadError::new(
            "mega_size_mismatch",
            format!(
                "Mega offered {declared_size} bytes for the update patch, but the catalog expects {expected}."
            ),
            false,
        ));
    }
    if cancel.is_some_and(CancelFlag::is_requested) {
        return Err(cancelled());
    }
    let preallocate = (declared_size >= PATCH_PARALLEL_THRESHOLD).then_some(declared_size);
    let mut guard = prepare_patch_temporary(destination, preallocate)?;
    let download_result = if declared_size >= PATCH_PARALLEL_THRESHOLD {
        download_and_decrypt_patch_parallel(
            &client,
            &download_url,
            &link,
            declared_size,
            guard.path(),
            cancel,
            &mut progress,
        )
        .await
    } else {
        download_and_decrypt_patch_single(
            &client,
            &download_url,
            &link,
            declared_size,
            guard.path(),
            cancel,
            &mut progress,
        )
        .await
    };
    if let Err(error) = download_result {
        drop(guard);
        return Err(error);
    }
    let sha256 =
        verify_hash_and_commit_patch(destination, guard.path(), declared_size, cancel).await?;
    guard.disarm();
    progress(declared_size, declared_size);
    Ok(MegaPatchDownloadSummary {
        path: destination.to_path_buf(),
        bytes: declared_size,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_MEGA_DOWNLOAD_BYTES, MAX_PATCH_DOWNLOAD_BYTES, MegaFileLink, PATCH_CHUNK_SIZE,
        PATCH_PARALLEL_THRESHOLD, PATCH_WORKERS, download_from_api,
        download_patch_archive_from_api, ensure_safe_patch_directory, redirect_target_is_allowed,
        validate_direct_download_url, validate_mega_size, validate_patch_size,
    };
    use crate::cancel::CancelFlag;
    use aes::Aes128;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ctr::Ctr128BE;
    use ctr::cipher::{KeyIvInit, StreamCipher};
    use sha1::{Digest, Sha1};
    use sha2::Sha256;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    const ID: &str = "1gAFzTaI";

    fn link_for(key_bytes: [u8; 32]) -> MegaFileLink {
        let encoded = URL_SAFE_NO_PAD.encode(key_bytes);
        MegaFileLink::parse(&format!("https://mega.nz/file/{ID}#{encoded}"))
            .expect("synthetic Mega link parses")
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha1::digest(bytes))
    }

    fn encrypt(link: &MegaFileLink, plaintext: &[u8]) -> Vec<u8> {
        let mut cipher = Ctr128BE::<Aes128>::new((&link.key).into(), (&link.iv).into());
        let mut encrypted = plaintext.to_vec();
        cipher.apply_keystream(&mut encrypted);
        encrypted
    }

    fn read_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let count = stream.read(&mut buffer).expect("mock request read");
            assert!(count > 0, "client closed before sending a request");
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let count = stream.read(&mut buffer).expect("mock request body");
            assert!(count > 0, "client closed before sending the request body");
            bytes.extend_from_slice(&buffer[..count]);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn respond(stream: &mut TcpStream, content_type: &str, body: &[u8]) {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();
    }

    struct MockMega {
        api_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MockMega {
        fn start(ciphertext: Vec<u8>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let api_url = format!("http://{address}/cs");
            let download_url = format!("http://{address}/download");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let thread = std::thread::spawn(move || {
                for index in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let request = read_request(&mut stream);
                    recorded.lock().unwrap().push(request);
                    if index == 0 {
                        let body =
                            format!(r#"[{{"g":"{download_url}","s":{}}}]"#, ciphertext.len());
                        respond(&mut stream, "application/json", body.as_bytes());
                    } else {
                        respond(&mut stream, "application/octet-stream", &ciphertext);
                    }
                }
            });
            Self {
                api_url,
                requests,
                thread: Some(thread),
            }
        }

        fn finish(mut self) -> Arc<Mutex<Vec<String>>> {
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
            Arc::clone(&self.requests)
        }
    }

    #[test]
    fn mega_link_parses_id_and_derives_key_and_iv() {
        let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let link = link_for(bytes);
        assert_eq!(link.id, ID);
        let expected_key: [u8; 16] =
            std::array::from_fn(|index| (index as u8) ^ ((index + 16) as u8));
        let expected_iv: [u8; 16] =
            std::array::from_fn(|index| if index < 8 { (index + 16) as u8 } else { 0 });
        assert_eq!(link.key, expected_key);
        assert_eq!(link.iv, expected_iv);

        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        for invalid in [
            format!("http://mega.nz/file/{ID}#{encoded}"),
            format!("https://example.invalid/file/{ID}#{encoded}"),
            format!("https://mega.nz/folder/{ID}#{encoded}"),
            format!("https://mega.nz/file/#{encoded}"),
            format!("https://mega.nz/file/{ID}"),
            format!(
                "https://mega.nz/file/{ID}#{}",
                URL_SAFE_NO_PAD.encode([0_u8; 31])
            ),
            format!("https://mega.nz/file/{ID}#{encoded}?x=1"),
        ] {
            assert!(MegaFileLink::parse(&invalid).is_err(), "accepted {invalid}");
        }
        assert!(validate_direct_download_url("http://example.invalid/file").is_err());
        assert!(validate_direct_download_url("https://user:pass@example.invalid/file").is_err());
    }

    #[tokio::test]
    async fn mega_download_decrypts_streams_progress_and_matches_sha1_against_loopback_mock() {
        let bytes: [u8; 32] =
            std::array::from_fn(|index| (index as u8).wrapping_mul(7).wrapping_add(3));
        let link = link_for(bytes);
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        let mega_url = format!("https://mega.nz/file/{ID}#{encoded}");
        let plaintext: Vec<u8> = (0..70_000_u32)
            .map(|index| ((index * 31 + 7) % 251) as u8)
            .collect();
        let ciphertext = encrypt(&link, &plaintext);
        let server = MockMega::start(ciphertext);
        let api_url = server.api_url.clone();
        let temp = tempdir().unwrap();
        let output = temp.path().join("tools-downloading.7z");
        let expected_sha1 = sha1_hex(&plaintext);
        let mut progress = Vec::new();
        let summary = download_from_api(
            &mega_url,
            &api_url,
            &output,
            &expected_sha1,
            None,
            |done, total| progress.push((done, total)),
        )
        .await
        .expect("loopback Mega download succeeds");
        assert_eq!(summary.bytes, plaintext.len() as u64);
        assert_eq!(summary.sha1, expected_sha1);
        assert_eq!(summary.path, output);
        assert_eq!(fs::read(&output).unwrap(), plaintext);
        assert_eq!(progress.first().copied(), Some((0, plaintext.len() as u64)));
        assert_eq!(
            progress.last().copied(),
            Some((plaintext.len() as u64, plaintext.len() as u64))
        );
        assert!(
            progress
                .windows(2)
                .any(|pair| pair[0].0 > 0 && pair[0].0 <= pair[1].0),
            "intermediate live progress was reported"
        );

        let requests = server.finish();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let first = &requests[0];
        assert!(first.starts_with("POST /cs "), "{first}");
        let (_, body) = first.split_once("\r\n\r\n").unwrap();
        let query: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(query, serde_json::json!([{"a":"g","g":1,"ssl":2,"p":ID}]));
        assert_eq!(
            query[0].get("ssl").and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert!(
            !first.contains(&encoded),
            "key fragment must never reach the API"
        );
        assert!(requests[1].starts_with("GET /download "), "{}", requests[1]);
    }

    #[tokio::test]
    async fn mega_download_rejects_bad_sha1_and_removes_temporary_file() {
        let bytes: [u8; 32] = std::array::from_fn(|index| (index as u8).wrapping_mul(3));
        let link = link_for(bytes);
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        let mega_url = format!("https://mega.nz/file/{ID}#{encoded}");
        let plaintext = b"the actual public archive bytes".repeat(100);
        let ciphertext = encrypt(&link, &plaintext);
        let server = MockMega::start(ciphertext);
        let api_url = server.api_url.clone();
        let temp = tempdir().unwrap();
        let output: PathBuf = temp.path().join("bad-hash-download.7z");
        let error = download_from_api(
            &mega_url,
            &api_url,
            &output,
            &sha1_hex(b"different expected archive"),
            None,
            |_, _| {},
        )
        .await
        .expect_err("bad SHA-1 must fail closed");
        assert_eq!(error.code, "mega_sha1_mismatch");
        assert!(!error.retryable);
        assert!(!output.exists(), "rejected temporary download was removed");
        server.finish();
    }

    #[tokio::test]
    async fn mega_download_honours_a_pre_cancelled_flag_without_network_or_output() {
        let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        let temp = tempdir().unwrap();
        let output = temp.path().join("cancelled.7z");
        let cancel = CancelFlag::new();
        cancel.request();
        let error = download_from_api(
            &format!("https://mega.nz/file/{ID}#{encoded}"),
            "http://127.0.0.1:9/cs",
            &output,
            &"a".repeat(40),
            Some(&cancel),
            |_, _| panic!("cancelled download must not report progress"),
        )
        .await
        .expect_err("pre-cancelled download stops");
        assert!(error.is_cancelled());
        assert!(!output.exists());
    }

    #[test]
    fn mega_size_ceiling_and_https_redirect_policy_reject_escape_hatches() {
        assert_eq!(validate_mega_size(37_755_381).unwrap(), 37_755_381);
        assert_eq!(
            validate_mega_size(MAX_MEGA_DOWNLOAD_BYTES).unwrap(),
            MAX_MEGA_DOWNLOAD_BYTES
        );
        assert_eq!(
            validate_mega_size(MAX_MEGA_DOWNLOAD_BYTES + 1)
                .unwrap_err()
                .code,
            "mega_size_limit"
        );
        assert_eq!(
            validate_mega_size(0).unwrap_err().code,
            "mega_size_mismatch"
        );
        let https = reqwest::Url::parse("https://download.example.invalid/file").unwrap();
        let http = reqwest::Url::parse("http://download.example.invalid/file").unwrap();
        let credentials =
            reqwest::Url::parse("https://user:pass@download.example.invalid/file").unwrap();
        assert!(redirect_target_is_allowed(&https));
        assert!(!redirect_target_is_allowed(&http));
        assert!(!redirect_target_is_allowed(&credentials));
    }

    #[tokio::test]
    async fn mega_api_file_larger_than_the_tools_ceiling_is_refused_before_download() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let api_url = format!("http://{address}/cs");
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _request = read_request(&mut stream);
            let body = format!(
                r#"[{{"g":"http://{address}/download","s":{}}}]"#,
                MAX_MEGA_DOWNLOAD_BYTES + 1
            );
            respond(&mut stream, "application/json", body.as_bytes());
        });
        let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let encoded = URL_SAFE_NO_PAD.encode(bytes);
        let mega_url = format!("https://mega.nz/file/{ID}#{encoded}");
        let temp = tempdir().unwrap();
        let output = temp.path().join("too-large.7z");
        let error = download_from_api(
            &mega_url,
            &api_url,
            &output,
            &"a".repeat(40),
            None,
            |_, _| panic!("oversized file must be refused before progress"),
        )
        .await
        .expect_err("oversized Mega file must fail");
        assert_eq!(error.code, "mega_size_limit");
        thread.join().unwrap();
        assert!(!output.exists());
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn request_target(request: &str) -> &str {
        request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
    }

    fn request_host(request: &str) -> String {
        request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("host")
                    .then(|| value.trim().to_owned())
            })
            .expect("loopback request carries Host header")
    }

    fn respond_status(
        stream: &mut TcpStream,
        status: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) {
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    struct PatchTestServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        accept: Option<JoinHandle<()>>,
        connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Drop for PatchTestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(accept) = self.accept.take() {
                let _ = accept.join();
            }
            let handles: Vec<_> = {
                let mut connections = self.connections.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *connections)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn serve_patch_test<F>(handler: F) -> PatchTestServer
    where
        F: Fn(TcpStream, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind Mega test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("Mega test address");
        let stop = Arc::new(AtomicBool::new(false));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<dyn Fn(TcpStream, String) + Send + Sync> = Arc::new(handler);
        let accept_stop = Arc::clone(&stop);
        let accept_connections = Arc::clone(&connections);
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = Arc::clone(&handler);
                        let connections = Arc::clone(&accept_connections);
                        let connection = thread::spawn(move || {
                            let mut stream = stream;
                            let _ = stream.set_nonblocking(false);
                            let request = read_request(&mut stream);
                            if !request.is_empty() {
                                handler(stream, request);
                            }
                        });
                        connections
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(connection);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        PatchTestServer {
            base_url: format!("http://{address}"),
            stop,
            accept: Some(accept),
            connections,
        }
    }

    fn patch_mega_url(key_bytes: [u8; 32]) -> String {
        format!(
            "https://mega.nz/file/{ID}#{}",
            URL_SAFE_NO_PAD.encode(key_bytes)
        )
    }

    #[test]
    fn patch_size_ceiling_and_range_constants_match_patch_policy() {
        assert_eq!(MAX_PATCH_DOWNLOAD_BYTES, 32 * 1024 * 1024 * 1024);
        assert_eq!(PATCH_PARALLEL_THRESHOLD, 16 * 1024 * 1024);
        assert_eq!(PATCH_CHUNK_SIZE, 4_194_304);
        assert_eq!(PATCH_CHUNK_SIZE % 16, 0);
        assert_eq!(PATCH_WORKERS, 6);
        assert_eq!(
            validate_patch_size(MAX_PATCH_DOWNLOAD_BYTES).unwrap(),
            MAX_PATCH_DOWNLOAD_BYTES
        );
        assert_eq!(
            validate_patch_size(MAX_PATCH_DOWNLOAD_BYTES + 1)
                .unwrap_err()
                .code,
            "mega_size_limit"
        );
        assert_eq!(
            validate_patch_size(0).unwrap_err().code,
            "mega_size_mismatch"
        );
        assert_eq!(MAX_MEGA_DOWNLOAD_BYTES, 64 * 1024 * 1024);
    }

    #[tokio::test]
    async fn patch_parallel_download_decrypts_chunks_and_matches_sha256() {
        let total = PATCH_PARALLEL_THRESHOLD + 4_099;
        let bytes: [u8; 32] =
            std::array::from_fn(|index| (index as u8).wrapping_mul(11).wrapping_add(5));
        let link = link_for(bytes);
        let mega_url = patch_mega_url(bytes);
        let plaintext: Vec<u8> = (0..total)
            .map(|index| ((index.wrapping_mul(31).wrapping_add(7)) % 251) as u8)
            .collect();
        let ciphertext = Arc::new(encrypt(&link, &plaintext));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let server_ciphertext = Arc::clone(&ciphertext);
        let server = serve_patch_test(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            if target == "/cs" {
                let download_url = format!("http://{}/download", request_host(&request));
                let body = format!(r#"[{{"g":"{download_url}","s":{total}}}]"#);
                respond_status(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
                return;
            }
            let Some(range) = target.strip_prefix("/download/") else {
                panic!("unexpected Mega request target {target}");
            };
            let (start, end) = range
                .split_once('-')
                .and_then(|(start, end)| {
                    Some((start.parse::<u64>().ok()?, end.parse::<u64>().ok()?))
                })
                .unwrap_or_else(|| panic!("invalid Mega range suffix {target}"));
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(target);
            let slice = &server_ciphertext[start as usize..=end as usize];
            respond_status(
                &mut stream,
                "200 OK",
                &[("Content-Length", slice.len().to_string())],
                slice,
            );
        });
        let api_url = format!("{}/cs", server.base_url);
        let temp = tempdir().unwrap();
        let destination = temp.path().join("patch.7z");
        let mut progress = Vec::new();
        let summary = download_patch_archive_from_api(
            &mega_url,
            &api_url,
            &destination,
            Some(total),
            None,
            |done, all| progress.push((done, all)),
        )
        .await
        .expect("parallel loopback Mega patch succeeds");
        drop(server);
        assert_eq!(summary.bytes, total);
        assert_eq!(summary.sha256, sha256_hex(&plaintext));
        assert_eq!(summary.path, destination);
        assert_eq!(fs::read(&destination).unwrap(), plaintext);
        assert!(!temp.path().join("patch.7z.mega.part").exists());
        assert_eq!(progress.first().copied(), Some((0, total)));
        assert_eq!(progress.last().copied(), Some((total, total)));

        let requests = requests.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(requests.len(), 5, "five 4 MiB chunks were requested");
        let mut expected = Vec::new();
        let mut start = 0_u64;
        while start < total {
            let end = (start + PATCH_CHUNK_SIZE).min(total) - 1;
            expected.push(format!("/download/{start}-{end}"));
            start += PATCH_CHUNK_SIZE;
        }
        let mut actual = requests.clone();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn patch_parallel_509_aborts_and_removes_temporary_file() {
        let total = PATCH_PARALLEL_THRESHOLD + 1;
        let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let mega_url = patch_mega_url(bytes);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let server = serve_patch_test(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            if target == "/cs" {
                let download_url = format!("http://{}/download", request_host(&request));
                let body = format!(r#"[{{"g":"{download_url}","s":{total}}}]"#);
                respond_status(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
                return;
            }
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(target);
            respond_status(&mut stream, "509 Bandwidth Limit Exceeded", &[], &[]);
        });
        let api_url = format!("{}/cs", server.base_url);
        let temp = tempdir().unwrap();
        let destination = temp.path().join("patch.7z");
        let error = download_patch_archive_from_api(
            &mega_url,
            &api_url,
            &destination,
            Some(total),
            None,
            |_, _| {},
        )
        .await
        .expect_err("HTTP 509 must fail the Mega attempt");
        assert_eq!(error.code, "mega_bandwidth_limit");
        assert!(!error.retryable);
        assert!(
            !requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "range workers sent at least one request"
        );
        drop(server);
        assert!(!destination.exists());
        assert!(!temp.path().join("patch.7z.mega.part").exists());
    }

    #[tokio::test]
    async fn patch_expected_size_mismatch_is_rejected_before_any_download() {
        let bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let mega_url = patch_mega_url(bytes);
        let download_requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&download_requests);
        let server = serve_patch_test(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            if target == "/cs" {
                let download_url = format!("http://{}/download", request_host(&request));
                let body = format!(r#"[{{"g":"{download_url}","s":1024}}]"#);
                respond_status(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
                return;
            }
            server_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(target);
            respond_status(&mut stream, "500 Test Error", &[], &[]);
        });
        let api_url = format!("{}/cs", server.base_url);
        let temp = tempdir().unwrap();
        let destination = temp.path().join("patch.7z");
        let error = download_patch_archive_from_api(
            &mega_url,
            &api_url,
            &destination,
            Some(2048),
            None,
            |_, _| panic!("size mismatch must not report progress"),
        )
        .await
        .expect_err("catalog size mismatch must stop before download");
        assert_eq!(error.code, "mega_size_mismatch");
        assert!(!error.retryable);
        assert!(
            download_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "no download endpoint request may be made"
        );
        drop(server);
        assert!(!destination.exists());
        assert!(!temp.path().join("patch.7z.mega.part").exists());
    }

    #[tokio::test]
    async fn patch_cancellation_removes_temporary_file_and_keeps_destination_absent() {
        let bytes: [u8; 32] =
            std::array::from_fn(|index| (index as u8).wrapping_mul(5).wrapping_add(1));
        let link = link_for(bytes);
        let mega_url = patch_mega_url(bytes);
        let plaintext = b"canceled patch bytes".repeat(4_000);
        let ciphertext = Arc::new(encrypt(&link, &plaintext));
        let started = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let server_ciphertext = Arc::clone(&ciphertext);
        let server_started = Arc::clone(&started);
        let server_gate = Arc::clone(&gate);
        let total = plaintext.len();
        let server = serve_patch_test(move |mut stream, request| {
            let target = request_target(&request).to_owned();
            if target == "/cs" {
                let download_url = format!("http://{}/download", request_host(&request));
                let body = format!(r#"[{{"g":"{download_url}","s":{total}}}]"#);
                respond_status(
                    &mut stream,
                    "200 OK",
                    &[("Content-Type", "application/json".to_owned())],
                    body.as_bytes(),
                );
                return;
            }
            assert_eq!(target, "/download");
            let first_end = 4_096.min(server_ciphertext.len());
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_ciphertext.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&server_ciphertext[..first_end]);
            let _ = stream.flush();
            server_started.store(true, Ordering::SeqCst);
            let (lock, ready) = &*server_gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                let (next, timeout) = ready
                    .wait_timeout(released, Duration::from_secs(2))
                    .unwrap_or_else(|e| e.into_inner());
                released = next;
                if timeout.timed_out() {
                    break;
                }
            }
            drop(released);
            let _ = stream.write_all(&server_ciphertext[first_end..]);
            let _ = stream.flush();
        });
        let api_url = format!("{}/cs", server.base_url);
        let temp = tempdir().unwrap();
        let destination = temp.path().join("patch.7z");
        let cancel = CancelFlag::new();
        let trigger_cancel = cancel.clone();
        let trigger_started = Arc::clone(&started);
        let trigger = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !trigger_started.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            trigger_cancel.request();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            download_patch_archive_from_api(
                &mega_url,
                &api_url,
                &destination,
                Some(total as u64),
                Some(&cancel),
                |_, _| {},
            ),
        )
        .await
        .expect("cancellation must stop promptly");
        trigger.join().unwrap();
        let error = result.expect_err("cancelled Mega patch download must stop");
        assert!(error.is_cancelled());
        {
            let (lock, ready) = &*gate;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            ready.notify_all();
        }
        drop(server);
        assert!(started.load(Ordering::SeqCst));
        assert!(!destination.exists());
        assert!(!temp.path().join("patch.7z.mega.part").exists());
    }

    #[cfg(windows)]
    #[test]
    fn safe_patch_directory_rejects_ancestor_junction_before_creating_directories() {
        let temp = tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let link = temp.path().join("linked");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture must be created");

        let requested = link.join("nested").join("patch");
        let error = ensure_safe_patch_directory(&requested)
            .expect_err("an ancestor junction must be rejected");
        assert_eq!(error.code, "mega_destination_invalid");
        assert!(
            !outside.join("nested").exists(),
            "validation must happen before create_dir_all writes through the junction"
        );
        fs::remove_dir(&link).unwrap();
    }
}
