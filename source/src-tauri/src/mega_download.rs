//! Bounded, cancelable public-file downloads from Mega.
//!
//! Mega file links carry the decryption key in the URL fragment. The fragment
//! never reaches the API: OpenWF derives the AES-128 key and CTR IV locally,
//! asks the public API for the direct download URL, then decrypts the streamed
//! bytes into a private temporary file before any archive inspection or
//! extraction. Integrity is enforced with the pinned caller-supplied SHA-1.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ctr::Ctr128BE;
use ctr::cipher::{KeyIvInit, StreamCipher};
use reqwest::{Client, Response, Url};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::AsyncWriteExt;

use crate::cancel::CancelFlag;
use crate::http_limits::read_response_text;

pub(crate) const MEGA_API_URL: &str = "https://g.api.mega.co.nz/cs";
const MEGA_API_BODY_LIMIT: usize = 64 * 1024;
/// The pinned 2015 Tools archive is about 36 MiB; cap any Mega response well
/// below that ceiling's next order of magnitude while bounding memory/disk use.
const MAX_MEGA_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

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

/// Resolve the temporary-direct download URL and expected plaintext size.
async fn request_download_info(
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
    let size = validate_mega_size(size)?;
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
    let client = Client::builder()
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
        })?;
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

#[cfg(test)]
mod tests {
    use super::{
        MAX_MEGA_DOWNLOAD_BYTES, MegaFileLink, download_from_api, redirect_target_is_allowed,
        validate_direct_download_url, validate_mega_size,
    };
    use crate::cancel::CancelFlag;
    use aes::Aes128;
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ctr::Ctr128BE;
    use ctr::cipher::{KeyIvInit, StreamCipher};
    use sha1::{Digest, Sha1};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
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
}
