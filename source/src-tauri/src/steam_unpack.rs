//! Native, single-pass Steam base assembly.
//!
//! Mango 0.1.14 verifies every cached chunk, then decrypts, decompresses and
//! hashes the same chunks again while writing files. This module performs
//! those steps once, on every available CPU core. It consumes only Mango's
//! manifest JSON, depot key file and raw chunk cache. Mango remains the
//! manifest/key/depot provider and the fallback materializer.
//!
//! Each unique cached chunk is read once. Its Steam AES envelope is removed,
//! its CDN compression is decoded, and the uncompressed bytes are checked
//! against `chunk.sha` before being written at every manifest `(file, offset)`
//! placement. An incompressible checkpoint that is not a known Steam wrapper
//! is accepted only when its exact size and SHA-1 already match. Assembled
//! files are then hashed against their required manifest `sha_content`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aes::Aes256;
use aes::cipher::{BlockDecrypt, BlockDecryptMut, KeyInit, KeyIvInit, block_padding::Pkcs7};
use cbc::Decryptor as CbcDecryptor;
use rayon::prelude::*;
use serde::{Deserialize, Deserializer};
use sha1::{Digest, Sha1};
use thiserror::Error;

use crate::cancel::CancelFlag;

const FLAG_ENCRYPTED: u32 = 4;
const FLAG_DIRECTORY: u32 = 64;
const FLAG_SYMLINK: u32 = 512;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const MAX_CHUNK_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_LZMA_MEMORY_KIB: u32 = 256 * 1024;
const HASH_BUFFER_BYTES: usize = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const DECODE_BATCH_TARGET_BYTES: u64 = 64 * 1024 * 1024;
const DECODE_BATCH_MAX_CHUNKS: usize = 256;
const ZERO_SHA1: &str = "0000000000000000000000000000000000000000";

#[derive(Debug, Error)]
pub enum SteamUnpackError {
    #[error("native Steam base unpacking was cancelled; cached chunks were retained for resume")]
    Cancelled,
    #[error("cached Steam chunk {sha} is corrupt ({reason}); only that chunk was removed")]
    CorruptChunk { sha: String, reason: String },
    #[error("cached Steam chunk {sha} is missing")]
    MissingChunk { sha: String },
    #[error("native Steam unpacking does not support this manifest: {0}")]
    UnsupportedFormat(String),
    #[error("invalid Steam manifest: {0}")]
    InvalidManifest(String),
    #[error("unsafe Steam manifest path {path:?}: {reason}")]
    UnsafePath { path: String, reason: String },
    #[error("Steam manifest contains a symlink entry {entry:?}; native unpacking refuses symlinks")]
    SymlinkEntry { entry: String },
    #[error("native Steam unpacker could not {operation} {path}: {source}")]
    Io {
        path: String,
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error(
        "assembled file {path:?} failed SHA-1 verification (expected {expected}, got {actual})"
    )]
    FileIntegrity {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("native Steam unpacker runtime failure: {0}")]
    Runtime(String),
}

impl SteamUnpackError {
    /// Only this class of failure is safe to hand to Mango as a fallback.
    /// Corrupt/missing chunks, unsafe paths and I/O failures stay visible.
    pub fn is_unsupported_format(&self) -> bool {
        matches!(self, Self::UnsupportedFormat(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpackProgress {
    pub chunks_done: u64,
    pub chunks_total: u64,
    /// Uncompressed bytes written to all manifest placements, including each
    /// use of a shared chunk. This is display progress, not disk usage.
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// True for the explicit transition from chunk assembly to the final
    /// on-disk SHA-1 verification pass. No more logical bytes are written then.
    pub verifying_files: bool,
}

struct ProgressThrottle {
    last_emit: Instant,
}

impl ProgressThrottle {
    fn new(now: Instant) -> Self {
        Self { last_emit: now }
    }

    fn should_emit(&mut self, now: Instant, final_sample: bool) -> bool {
        if final_sample || now.saturating_duration_since(self.last_emit) >= PROGRESS_INTERVAL {
            self.last_emit = now;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackSummary {
    pub chunks_verified: u64,
    pub placements_written: u64,
    pub bytes_written: u64,
    pub files_written: u64,
    pub threads: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug)]
pub struct SteamManifest {
    files: Vec<ManifestFile>,
    chunks: Vec<ChunkTask>,
    bytes_total: u64,
    placements_total: u64,
}

#[derive(Debug)]
struct ManifestFile {
    relative: String,
    components: Vec<String>,
    is_directory: bool,
    size: u64,
    sha_content: Option<String>,
    /// Chunk references for this file in strict ascending offset order.
    file_placements: Vec<(usize, u64)>,
}

#[derive(Debug)]
struct ChunkTask {
    sha: String,
    uncompressed_bytes: u64,
    placement_count: usize,
}

#[derive(Deserialize)]
struct RawManifest {
    #[serde(default)]
    files: Vec<RawFile>,
    #[serde(default)]
    filenames_encrypted: Option<bool>,
}

#[derive(Deserialize)]
struct RawFile {
    filename: String,
    #[serde(default, deserialize_with = "deserialize_u64_default")]
    size: u64,
    #[serde(default)]
    flags: Option<u32>,
    #[serde(default)]
    sha_content: Option<String>,
    #[serde(default)]
    linktarget: Option<String>,
    #[serde(default)]
    chunks: Vec<RawChunk>,
}

#[derive(Deserialize)]
struct RawChunk {
    sha: String,
    #[serde(deserialize_with = "deserialize_u64")]
    offset: u64,
    #[serde(deserialize_with = "deserialize_u64")]
    cb_original: u64,
    // `cb_compressed` is wire metadata, not needed after the native prefetcher
    // has filled the cache. Unknown fields are deliberately accepted because
    // Mango's JSON also contains CRC and manifest metadata fields.
}

#[derive(Deserialize)]
#[serde(untagged)]
enum U64Json {
    Number(u64),
    Text(String),
}

fn parse_u64_json<E: serde::de::Error>(value: U64Json) -> Result<u64, E> {
    match value {
        U64Json::Number(number) => Ok(number),
        U64Json::Text(text) => text
            .parse::<u64>()
            .map_err(|_| E::custom("expected an unsigned integer or decimal integer string")),
    }
}

fn deserialize_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    parse_u64_json(U64Json::deserialize(deserializer)?)
}

fn deserialize_u64_default<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    parse_u64_json(U64Json::deserialize(deserializer)?)
}

fn is_hex_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn normalize_sha(value: &str) -> Option<String> {
    is_hex_sha(value).then(|| value.to_ascii_lowercase())
}

fn invalid_manifest(message: impl Into<String>) -> SteamUnpackError {
    SteamUnpackError::InvalidManifest(message.into())
}

fn unsafe_path(path: &str, reason: impl Into<String>) -> SteamUnpackError {
    SteamUnpackError::UnsafePath {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn reserved_windows_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "CONIN$"
            | "CONOUT$"
    )
}

/// Convert a manifest filename into strictly relative, normal Windows path
/// components. Both Steam separator spellings are accepted; device paths,
/// alternate data streams, drive-relative names and traversal are not.
fn validate_components(
    raw: &str,
    is_directory: bool,
) -> Result<(String, Vec<String>), SteamUnpackError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(unsafe_path(raw, "filename is empty or contains NUL"));
    }
    let trimmed = if is_directory {
        raw.trim_end_matches(['\\', '/'])
    } else {
        raw
    };
    if trimmed.is_empty()
        || trimmed.starts_with(['\\', '/'])
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return Err(unsafe_path(
            raw,
            "absolute, drive-prefixed, rooted or alternate-stream names are refused",
        ));
    }
    let mut components = Vec::new();
    for component in trimmed.split(['\\', '/']) {
        if component.is_empty() || component == "." || component == ".." {
            return Err(unsafe_path(
                raw,
                "empty, current-directory or parent-directory components are refused",
            ));
        }
        if component.ends_with([' ', '.'])
            || component.chars().any(|character| {
                character < ' ' || matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
            })
            || reserved_windows_name(component)
        {
            return Err(unsafe_path(
                raw,
                "a component is not a normal Windows filename",
            ));
        }
        components.push(component.to_owned());
    }
    if components.is_empty() {
        return Err(unsafe_path(raw, "path has no components"));
    }
    Ok((components.join("\\"), components))
}

/// Parse and validate the JSON exported by Mango's `to-json`. Validation is
/// completed before any target directory or file is created.
pub fn parse_manifest(bytes: &[u8]) -> Result<SteamManifest, SteamUnpackError> {
    let raw: RawManifest = serde_json::from_slice(bytes)
        .map_err(|error| invalid_manifest(format!("JSON could not be parsed: {error}")))?;
    if raw.filenames_encrypted == Some(true) {
        return Err(SteamUnpackError::UnsupportedFormat(
            "manifest filenames are still encrypted".to_owned(),
        ));
    }
    if raw.files.is_empty() {
        return Err(invalid_manifest("manifest contains no files"));
    }

    let mut files = Vec::new();
    let mut chunks: Vec<ChunkTask> = Vec::new();
    let mut chunk_index: HashMap<String, usize> = HashMap::new();
    let mut path_kinds: HashMap<String, bool> = HashMap::new();
    let mut bytes_total = 0_u64;
    let mut placements_total = 0_u64;

    for file in raw.files {
        let flags = file.flags.unwrap_or(0);
        let has_link_target = file
            .linktarget
            .as_deref()
            .is_some_and(|target| !target.is_empty());
        if flags & FLAG_SYMLINK != 0 || has_link_target {
            return Err(SteamUnpackError::SymlinkEntry {
                entry: file.filename,
            });
        }
        if flags & FLAG_ENCRYPTED != 0 {
            return Err(SteamUnpackError::UnsupportedFormat(format!(
                "manifest entry {:?} has per-file encryption enabled",
                file.filename
            )));
        }
        let is_directory = flags & FLAG_DIRECTORY != 0;
        let (relative, components) = validate_components(&file.filename, is_directory)?;
        let path_key = relative.to_lowercase();
        match path_kinds.get(&path_key) {
            Some(true) if is_directory => {
                // Repeating an explicit directory entry is harmless.
                continue;
            }
            Some(_) => {
                return Err(invalid_manifest(format!(
                    "path {relative:?} occurs more than once (case-insensitive)"
                )));
            }
            None => {
                path_kinds.insert(path_key.clone(), is_directory);
            }
        }

        if is_directory {
            if file.size != 0 || !file.chunks.is_empty() {
                return Err(invalid_manifest(format!(
                    "directory {relative:?} declares file bytes or chunks"
                )));
            }
            files.push(ManifestFile {
                relative,
                components,
                is_directory: true,
                size: 0,
                sha_content: None,
                file_placements: Vec::new(),
            });
            continue;
        }

        let sha_content = match file.sha_content.as_deref() {
            Some(value) if value.eq_ignore_ascii_case(ZERO_SHA1) => {
                if file.size == 0 {
                    // Some Mango exports use an all-zero placeholder for empty
                    // files. The pre-created, truncated target is already the
                    // complete content, so no readback digest is needed.
                    None
                } else {
                    return Err(SteamUnpackError::UnsupportedFormat(format!(
                        "non-empty file {relative:?} has an all-zero SHA-1 placeholder"
                    )));
                }
            }
            None | Some("") => {
                if file.size == 0 {
                    None
                } else {
                    return Err(SteamUnpackError::UnsupportedFormat(format!(
                        "file {relative:?} has no file-level SHA-1 digest"
                    )));
                }
            }
            Some(value) => Some(normalize_sha(value).ok_or_else(|| {
                invalid_manifest(format!(
                    "file {relative:?} has an invalid sha_content digest"
                ))
            })?),
        };
        if file.size == 0 {
            if !file.chunks.is_empty() {
                return Err(invalid_manifest(format!(
                    "empty file {relative:?} unexpectedly declares chunks"
                )));
            }
            files.push(ManifestFile {
                relative,
                components,
                is_directory: false,
                size: 0,
                sha_content,
                file_placements: Vec::new(),
            });
            continue;
        }
        if file.chunks.is_empty() {
            return Err(invalid_manifest(format!(
                "non-empty file {relative:?} has no chunks"
            )));
        }
        let mut file_placements = Vec::new();
        let mut ordered = file.chunks;
        ordered.sort_by_key(|chunk| chunk.offset);
        let mut covered = 0_u64;
        for chunk in ordered {
            if chunk.cb_original == 0 || chunk.cb_original > MAX_CHUNK_BYTES {
                return Err(invalid_manifest(format!(
                    "file {relative:?} declares an unsupported chunk size {}",
                    chunk.cb_original
                )));
            }
            if chunk.offset != covered {
                return Err(invalid_manifest(format!(
                    "file {relative:?} has a gap or overlap at byte {covered} (chunk offset {})",
                    chunk.offset
                )));
            }
            covered = covered.checked_add(chunk.cb_original).ok_or_else(|| {
                invalid_manifest(format!("file {relative:?} byte range overflows"))
            })?;
            if covered > file.size {
                return Err(invalid_manifest(format!(
                    "file {relative:?} chunks exceed its declared size"
                )));
            }
            let sha = normalize_sha(&chunk.sha).ok_or_else(|| {
                invalid_manifest(format!(
                    "file {relative:?} has invalid chunk SHA-1 {:?}",
                    chunk.sha
                ))
            })?;
            let index = match chunk_index.get(&sha) {
                Some(&index) => {
                    let task: &mut ChunkTask = &mut chunks[index];
                    if task.uncompressed_bytes != chunk.cb_original {
                        return Err(invalid_manifest(format!(
                            "chunk {sha} is reused with conflicting uncompressed sizes"
                        )));
                    }
                    task.placement_count = task.placement_count.saturating_add(1);
                    index
                }
                None => {
                    chunk_index.insert(sha.clone(), chunks.len());
                    chunks.push(ChunkTask {
                        sha,
                        uncompressed_bytes: chunk.cb_original,
                        placement_count: 1,
                    });
                    chunks.len() - 1
                }
            };
            file_placements.push((index, chunk.offset));
            placements_total = placements_total.saturating_add(1);
            bytes_total = bytes_total
                .checked_add(chunk.cb_original)
                .ok_or_else(|| invalid_manifest("total output bytes overflow"))?;
        }
        if covered != file.size {
            return Err(invalid_manifest(format!(
                "file {relative:?} chunks cover {covered} of {} declared bytes",
                file.size
            )));
        }
        files.push(ManifestFile {
            relative,
            components,
            is_directory: false,
            size: file.size,
            sha_content,
            file_placements,
        });
    }

    if files.is_empty() {
        return Err(invalid_manifest("manifest contains no usable entries"));
    }
    // A path cannot be both a file and an ancestor directory. Checking after
    // all rows also catches a late file entry matching an earlier implicit
    // directory prefix.
    for path in path_kinds.keys() {
        for (index, _) in path.match_indices('\\') {
            if path_kinds.get(&path[..index]) == Some(&false) {
                return Err(invalid_manifest(format!(
                    "path {path:?} is beneath an entry that is a file"
                )));
            }
        }
    }
    Ok(SteamManifest {
        files,
        chunks,
        bytes_total,
        placements_total,
    })
}

fn ensure_safe_root(root: &Path) -> Result<(), SteamUnpackError> {
    let display = root.display().to_string();
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if crate::file_ops::is_forbidden_link_reparse(root, &metadata)
                || !metadata.file_type().is_dir()
            {
                return Err(SteamUnpackError::UnsafePath {
                    path: display,
                    reason: "base output root is a symlink, reparse point or non-directory"
                        .to_owned(),
                });
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(root).map_err(|error| SteamUnpackError::Io {
                path: display.clone(),
                operation: "create base output root",
                source: error,
            })?;
            let metadata = fs::symlink_metadata(root).map_err(|error| SteamUnpackError::Io {
                path: display.clone(),
                operation: "inspect new base output root",
                source: error,
            })?;
            if crate::file_ops::is_forbidden_link_reparse(root, &metadata)
                || !metadata.file_type().is_dir()
            {
                return Err(SteamUnpackError::UnsafePath {
                    path: display,
                    reason: "new base output root is not a normal directory".to_owned(),
                });
            }
        }
        Err(error) => {
            return Err(SteamUnpackError::Io {
                path: display,
                operation: "inspect base output root",
                source: error,
            });
        }
    }
    Ok(())
}

fn ensure_safe_directory(
    root: &Path,
    components: &[String],
    relative: &str,
) -> Result<(), SteamUnpackError> {
    let mut current = root.to_path_buf();
    for component in components {
        current.push(component);
        let display = current.display().to_string();
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if crate::file_ops::is_forbidden_link_reparse(&current, &metadata)
                    || !metadata.file_type().is_dir()
                {
                    return Err(unsafe_path(
                        relative,
                        format!(
                            "existing path component {} is a symlink, reparse point or file",
                            current.display()
                        ),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|error| SteamUnpackError::Io {
                    path: display.clone(),
                    operation: "create target directory",
                    source: error,
                })?;
                let metadata =
                    fs::symlink_metadata(&current).map_err(|error| SteamUnpackError::Io {
                        path: display.clone(),
                        operation: "inspect new target directory",
                        source: error,
                    })?;
                if crate::file_ops::is_forbidden_link_reparse(&current, &metadata)
                    || !metadata.file_type().is_dir()
                {
                    return Err(unsafe_path(
                        relative,
                        "new target directory is not a normal directory",
                    ));
                }
            }
            Err(error) => {
                return Err(SteamUnpackError::Io {
                    path: display,
                    operation: "inspect target directory",
                    source: error,
                });
            }
        }
    }
    Ok(())
}

fn open_existing_or_new_target(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    // Do not truncate while opening: the opened handle must be validated as a
    // regular, non-link file before its length is changed.
    options.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Never follow a final-component reparse point. The opened handle's
        // metadata is checked again before any truncation or write.
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

fn prepare_targets(
    root: &Path,
    manifest: &SteamManifest,
) -> Result<Vec<Option<Arc<File>>>, SteamUnpackError> {
    ensure_safe_root(root)?;
    for file in &manifest.files {
        let directory_parts = if file.is_directory {
            &file.components[..]
        } else {
            &file.components[..file.components.len() - 1]
        };
        ensure_safe_directory(root, directory_parts, &file.relative)?;
    }

    let mut handles: Vec<Option<Arc<File>>> = Vec::with_capacity(manifest.files.len());
    for file in &manifest.files {
        if file.is_directory {
            handles.push(None);
            continue;
        }
        let mut destination = root.to_path_buf();
        for component in &file.components {
            destination.push(component);
        }
        let display = destination.display().to_string();
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if crate::file_ops::is_forbidden_link_reparse(&destination, &metadata)
                    || !metadata.file_type().is_file()
                {
                    return Err(unsafe_path(
                        &file.relative,
                        "target exists as a symlink, reparse point or non-file",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(SteamUnpackError::Io {
                    path: display,
                    operation: "inspect target file",
                    source: error,
                });
            }
        }
        let handle =
            open_existing_or_new_target(&destination).map_err(|error| SteamUnpackError::Io {
                path: display.clone(),
                operation: "open target file",
                source: error,
            })?;
        let metadata = handle.metadata().map_err(|error| SteamUnpackError::Io {
            path: display.clone(),
            operation: "inspect opened target file",
            source: error,
        })?;
        if crate::file_ops::is_forbidden_link_reparse(&destination, &metadata)
            || !metadata.file_type().is_file()
        {
            return Err(unsafe_path(
                &file.relative,
                "opened target is a symlink, reparse point or non-file",
            ));
        }
        handle.set_len(0).map_err(|error| SteamUnpackError::Io {
            path: display.clone(),
            operation: "truncate target file to empty before sequential assembly",
            source: error,
        })?;
        handles.push(Some(Arc::new(handle)));
    }
    Ok(handles)
}

#[cfg(windows)]
fn positioned_write(file: &File, data: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, data, offset)
}

#[cfg(unix)]
fn positioned_write(file: &File, data: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, data, offset)
}

#[cfg(windows)]
fn positioned_read(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
}

#[cfg(unix)]
fn positioned_read(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buffer, offset)
}

fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    while !data.is_empty() {
        let written = positioned_write(file, data, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "positioned write made no progress",
            ));
        }
        data = &data[written..];
        offset = offset
            .checked_add(written as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target offset overflow"))?;
    }
    Ok(())
}

type Aes256CbcDec = CbcDecryptor<Aes256>;

fn decrypt_steam_chunk(input: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    if input.len() < 32 || !(input.len() - 16).is_multiple_of(16) {
        return Err("encrypted chunk length is not a non-empty AES block sequence".to_owned());
    }
    let aes = Aes256::new(key.into());
    let mut iv = aes::cipher::Block::<Aes256>::default();
    iv.copy_from_slice(&input[..16]);
    // Node's SteamCrypto.symmetricDecrypt decrypts the first block with
    // AES-256-ECB and no unpadding, then uses that plaintext block as the IV.
    aes.decrypt_block(&mut iv);
    let mut plaintext = input[16..].to_vec();
    let decryptor = Aes256CbcDec::new(key.into(), &iv);
    let unpadded = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut plaintext)
        .map_err(|_| "AES-256-CBC padding check failed".to_owned())?;
    let length = unpadded.len();
    plaintext.truncate(length);
    Ok(plaintext)
}

fn decompress_vzip(data: &[u8], expected_size: usize) -> Result<Vec<u8>, String> {
    if data.len() < 22 || &data[..3] != b"VZa" {
        return Err("truncated or malformed VZip header".to_owned());
    }
    let properties = &data[7..12];
    let compressed = &data[12..data.len() - 10];
    let trailer = &data[data.len() - 10..];
    let expected_crc = u32::from_le_bytes(trailer[..4].try_into().expect("four-byte CRC"));
    let declared_size = u32::from_le_bytes(trailer[4..8].try_into().expect("four-byte VZip size"));
    if &trailer[8..] != b"zv" {
        return Err("VZip footer magic is missing".to_owned());
    }
    if declared_size as u64 != expected_size as u64 {
        return Err(format!(
            "VZip size {declared_size} does not match manifest chunk size {expected_size}"
        ));
    }
    let dictionary_size = u32::from_le_bytes(
        properties[1..5]
            .try_into()
            .expect("four-byte LZMA dictionary"),
    );
    let memory_kib = lzma_rust2::lzma_get_memory_usage_by_props(dictionary_size, properties[0])
        .map_err(|error| format!("invalid VZip LZMA properties: {error}"))?;
    if memory_kib > MAX_LZMA_MEMORY_KIB {
        return Err(format!(
            "VZip LZMA dictionary needs {memory_kib} KiB, above the {MAX_LZMA_MEMORY_KIB} KiB limit"
        ));
    }
    let mut reader = lzma_rust2::LzmaReader::new_with_props(
        compressed,
        expected_size as u64,
        properties[0],
        dictionary_size,
        None,
    )
    .map_err(|error| format!("VZip LZMA decoder setup failed: {error}"))?;
    let mut output = vec![0_u8; expected_size];
    reader
        .read_exact(&mut output)
        .map_err(|error| format!("VZip LZMA decode failed: {error}"))?;
    if crc32fast::hash(&output) != expected_crc {
        return Err("VZip decompressed CRC32 mismatch".to_owned());
    }
    Ok(output)
}

fn decompress_zip(data: &[u8], expected_size: usize) -> Result<Vec<u8>, String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(data))
        .map_err(|error| format!("ZIP directory could not be parsed: {error}"))?;
    let mut entry = archive
        .by_index(0)
        .map_err(|error| format!("ZIP payload entry is unavailable: {error}"))?;
    if entry.is_dir() {
        return Err("ZIP payload entry is a directory".to_owned());
    }
    if entry.encrypted() {
        return Err("ZIP payload entry is unexpectedly encrypted".to_owned());
    }
    if entry.size() != expected_size as u64 {
        return Err(format!(
            "ZIP entry size {} does not match manifest chunk size {expected_size}",
            entry.size()
        ));
    }
    let expected_crc = entry.crc32();
    let mut output = Vec::with_capacity(expected_size);
    entry
        .by_ref()
        .take(expected_size as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|error| format!("ZIP payload decompression failed: {error}"))?;
    if output.len() != expected_size {
        return Err(format!(
            "ZIP payload produced {} bytes, expected {expected_size}",
            output.len()
        ));
    }
    if crc32fast::hash(&output) != expected_crc {
        return Err("ZIP payload CRC32 mismatch".to_owned());
    }
    Ok(output)
}

fn decompress_zstd(data: &[u8], expected_size: usize) -> Result<Vec<u8>, String> {
    if data.len() < 23 || &data[..4] != b"VSZa" {
        return Err("truncated or malformed Zstd header".to_owned());
    }
    let compressed = &data[8..data.len() - 15];
    let trailer = &data[data.len() - 15..];
    let expected_crc = u32::from_le_bytes(trailer[..4].try_into().expect("four-byte CRC"));
    let declared_size = u32::from_le_bytes(trailer[4..8].try_into().expect("four-byte Zstd size"));
    if &trailer[12..] != b"zsv" {
        return Err("Zstd footer magic is missing".to_owned());
    }
    if declared_size as u64 != expected_size as u64 {
        return Err(format!(
            "Zstd size {declared_size} does not match manifest chunk size {expected_size}"
        ));
    }
    let output = zstd::bulk::decompress(compressed, expected_size)
        .map_err(|error| format!("Zstd decompression failed: {error}"))?;
    if output.len() != expected_size {
        return Err(format!(
            "Zstd produced {} bytes, expected {expected_size}",
            output.len()
        ));
    }
    if crc32fast::hash(&output) != expected_crc {
        return Err("Zstd decompressed CRC32 mismatch".to_owned());
    }
    Ok(output)
}

fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

fn sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hex_digest(&hasher.finalize())
}

fn verify_and_decode(
    encrypted: &[u8],
    key: &[u8; 32],
    expected_size: u64,
    expected_sha: &str,
) -> Result<Vec<u8>, String> {
    if expected_size == 0 || expected_size > MAX_CHUNK_BYTES {
        return Err("manifest chunk size is outside the supported range".to_owned());
    }
    let compressed = decrypt_steam_chunk(encrypted, key)?;
    let output = if compressed.starts_with(b"VZa") {
        decompress_vzip(&compressed, expected_size as usize)?
    } else if compressed.starts_with(b"PK\x03\x04") {
        decompress_zip(&compressed, expected_size as usize)?
    } else if compressed.starts_with(b"VSZa") {
        decompress_zstd(&compressed, expected_size as usize)?
    } else {
        // Mango 0.1.14 has no raw branch. Keeping this exact authenticated
        // fallback handles a legitimately uncompressed plaintext without
        // blessing random corruption: both the declared length and SHA-1
        // must match before it can be written.
        if compressed.len() as u64 == expected_size && sha1_hex(&compressed) == expected_sha {
            compressed
        } else {
            return Err(format!(
                "unknown CDN compression magic {:02x?}",
                &compressed[..compressed.len().min(4)]
            ));
        }
    };
    if output.len() as u64 != expected_size {
        return Err(format!(
            "decoded size {} does not match manifest size {expected_size}",
            output.len()
        ));
    }
    let actual = sha1_hex(&output);
    if actual != expected_sha {
        return Err(format!(
            "SHA-1 mismatch (expected {expected_sha}, got {actual})"
        ));
    }
    Ok(output)
}

fn runtime_error(path: &Path, operation: &'static str, source: io::Error) -> SteamUnpackError {
    SteamUnpackError::Io {
        path: path.display().to_string(),
        operation,
        source,
    }
}

fn check_cancel(cancel: Option<&CancelFlag>) -> Result<(), SteamUnpackError> {
    if cancel.is_some_and(CancelFlag::is_requested) {
        Err(SteamUnpackError::Cancelled)
    } else {
        Ok(())
    }
}

fn remove_corrupt_chunk(path: &Path, sha: &str, reason: String) -> SteamUnpackError {
    match fs::remove_file(path) {
        Ok(()) => SteamUnpackError::CorruptChunk {
            sha: sha.to_owned(),
            reason,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => SteamUnpackError::CorruptChunk {
            sha: sha.to_owned(),
            reason,
        },
        Err(error) => SteamUnpackError::Io {
            path: path.display().to_string(),
            operation: "remove corrupt cached chunk",
            source: error,
        },
    }
}

fn decode_cached_chunk(
    task: &ChunkTask,
    key: &[u8; 32],
    chunk_directory: &Path,
    cancel: Option<&CancelFlag>,
) -> Result<Vec<u8>, SteamUnpackError> {
    check_cancel(cancel)?;
    let source = chunk_directory.join(&task.sha);
    let encrypted = match fs::read(&source) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(SteamUnpackError::MissingChunk {
                sha: task.sha.clone(),
            });
        }
        Err(error) => return Err(runtime_error(&source, "read cached chunk", error)),
    };
    check_cancel(cancel)?;
    let output = match verify_and_decode(&encrypted, key, task.uncompressed_bytes, &task.sha) {
        Ok(output) => output,
        Err(reason) => return Err(remove_corrupt_chunk(&source, &task.sha, reason)),
    };
    Ok(output)
}

fn hash_open_file_with_hook<F: FnMut()>(
    file: &File,
    size: u64,
    cancel: Option<&CancelFlag>,
    path: &Path,
    mut after_buffer: F,
) -> Result<String, SteamUnpackError> {
    check_cancel(cancel)?;
    let mut hasher = Sha1::new();
    let mut buffer = vec![0_u8; HASH_BUFFER_BYTES];
    let mut offset = 0_u64;
    while offset < size {
        check_cancel(cancel)?;
        let remaining = usize::try_from(size - offset).unwrap_or(usize::MAX);
        let wanted = remaining.min(buffer.len());
        let read = loop {
            match positioned_read(file, &mut buffer[..wanted], offset) {
                Ok(0) => {
                    return Err(SteamUnpackError::Io {
                        path: path.display().to_string(),
                        operation: "hash assembled target file",
                        source: io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "assembled file is shorter than its manifest size",
                        ),
                    });
                }
                Ok(read) => break read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(runtime_error(
                        path,
                        "read assembled target file for hashing",
                        error,
                    ));
                }
            }
        };
        hasher.update(&buffer[..read]);
        offset = offset
            .checked_add(read as u64)
            .ok_or_else(|| SteamUnpackError::Runtime("hashed file offset overflow".to_owned()))?;
        after_buffer();
    }
    check_cancel(cancel)?;
    Ok(hex_digest(&hasher.finalize()))
}

fn hash_open_file(
    file: &File,
    size: u64,
    cancel: Option<&CancelFlag>,
    path: &Path,
) -> Result<String, SteamUnpackError> {
    hash_open_file_with_hook(file, size, cancel, path, || {})
}

fn verify_assembled_files(
    root: &Path,
    manifest: &SteamManifest,
    handles: &[Option<Arc<File>>],
    cancel: Option<&CancelFlag>,
) -> Result<(), SteamUnpackError> {
    manifest
        .files
        .par_iter()
        .enumerate()
        .filter(|(_, file)| !file.is_directory && file.sha_content.is_some())
        .try_for_each(|(index, file)| {
            check_cancel(cancel)?;
            let expected = file
                .sha_content
                .as_deref()
                .expect("filter selected files with a content digest");
            let handle = handles[index]
                .as_ref()
                .expect("validated regular file has an opened handle");
            let target = root.join(&file.relative);
            let actual = hash_open_file(handle, file.size, cancel, &target)?;
            if actual != expected {
                return Err(SteamUnpackError::FileIntegrity {
                    path: file.relative.clone(),
                    expected: expected.to_owned(),
                    actual,
                });
            }
            Ok(())
        })
}

/// Assemble a verified base from already prefetched Mango chunks.
///
/// All target directories/files are prepared before workers start. Each
/// cached chunk is decoded and hashed exactly once; shared chunks fan out via
/// positioned writes. A bad cached chunk is the only file this function
/// removes. Cancellation or any error leaves every other cached chunk intact.
pub fn unpack_steam_base(
    manifest: &SteamManifest,
    depot_key: &[u8; 32],
    chunk_directory: &Path,
    install_directory: &Path,
    cancel: Option<&CancelFlag>,
    progress: &(dyn Fn(UnpackProgress) + Sync),
) -> Result<UnpackSummary, SteamUnpackError> {
    let started = Instant::now();
    check_cancel(cancel)?;
    let threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let chunks_total = manifest.chunks.len() as u64;
    let bytes_total = manifest.bytes_total;
    progress(UnpackProgress {
        chunks_done: 0,
        chunks_total,
        bytes_done: 0,
        bytes_total,
        verifying_files: false,
    });
    let handles = prepare_targets(install_directory, manifest)?;
    check_cancel(cancel)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("openwf-steam-unpack-{index}"))
        .build()
        .map_err(|error| SteamUnpackError::Runtime(format!("create worker pool: {error}")))?;

    let (chunks_done, bytes_done): (u64, u64) =
        pool.install(|| -> Result<(u64, u64), SteamUnpackError> {
            let mut chunks_done = 0_u64;
            let mut bytes_done = 0_u64;
            let mut throttle = ProgressThrottle::new(Instant::now());
            let mut remaining_placements: Vec<usize> = manifest
                .chunks
                .iter()
                .map(|chunk| chunk.placement_count)
                .collect();
            let mut shared_cache: HashMap<usize, Arc<Vec<u8>>> = HashMap::new();

            // Process each file from byte zero upward. Decoding happens in bounded
            // parallel batches, then the main pool thread writes that batch into
            // the current file in strict offset order so NTFS ValidDataLength
            // advances monotonically without zero-fill amplification.
            for (file_index, file) in manifest.files.iter().enumerate() {
                if file.is_directory || file.file_placements.is_empty() {
                    continue;
                }
                let target = handles[file_index]
                    .as_ref()
                    .expect("validated regular file has an opened handle");
                let mut cursor = 0_usize;
                while cursor < file.file_placements.len() {
                    check_cancel(cancel)?;
                    let batch_start = cursor;
                    let mut batch_end = cursor;
                    let mut batch_bytes = 0_u64;
                    while batch_end < file.file_placements.len() {
                        let (chunk_index, _) = file.file_placements[batch_end];
                        let next_bytes = manifest.chunks[chunk_index].uncompressed_bytes;
                        if batch_end > batch_start
                            && (batch_bytes.saturating_add(next_bytes) > DECODE_BATCH_TARGET_BYTES
                                || batch_end - batch_start >= DECODE_BATCH_MAX_CHUNKS)
                        {
                            break;
                        }
                        batch_bytes = batch_bytes.saturating_add(next_bytes);
                        batch_end += 1;
                    }
                    let batch = &file.file_placements[batch_start..batch_end];
                    let mut seen = HashSet::new();
                    let mut to_decode = Vec::new();
                    for &(chunk_index, _) in batch {
                        if !shared_cache.contains_key(&chunk_index) && seen.insert(chunk_index) {
                            to_decode.push(chunk_index);
                        }
                    }
                    let mut decoded_unique: HashMap<usize, Arc<Vec<u8>>> = HashMap::new();
                    if !to_decode.is_empty() {
                        let decoded = to_decode
                            .par_iter()
                            .map(|&chunk_index| {
                                let task = &manifest.chunks[chunk_index];
                                (
                                    chunk_index,
                                    decode_cached_chunk(task, depot_key, chunk_directory, cancel)
                                        .map(Arc::new),
                                )
                            })
                            .collect::<Vec<_>>();
                        for (chunk_index, result) in decoded {
                            let bytes = result?;
                            if manifest.chunks[chunk_index].placement_count > 1 {
                                // Keep decoded bytes only for genuinely shared chunks
                                // until their last placement has been written.
                                shared_cache.insert(chunk_index, bytes);
                            } else {
                                decoded_unique.insert(chunk_index, bytes);
                            }
                        }
                    }
                    for &(chunk_index, offset) in batch {
                        check_cancel(cancel)?;
                        let task = &manifest.chunks[chunk_index];
                        let data = shared_cache
                            .get(&chunk_index)
                            .or_else(|| decoded_unique.get(&chunk_index))
                            .expect("a batch decodes every chunk needed by its placements");
                        write_all_at(target, data.as_slice(), offset).map_err(|error| {
                            SteamUnpackError::Io {
                                path: format!("{} at byte {}", task.sha, offset),
                                operation: "write verified chunk into target file",
                                source: error,
                            }
                        })?;
                        bytes_done = bytes_done.saturating_add(task.uncompressed_bytes);
                        let remaining = remaining_placements
                            .get_mut(chunk_index)
                            .expect("validated chunk placement exists");
                        *remaining = remaining.saturating_sub(1);
                        if *remaining == 0 {
                            chunks_done = chunks_done.saturating_add(1);
                            shared_cache.remove(&chunk_index);
                        }
                        if task.placement_count == 1 {
                            decoded_unique.remove(&chunk_index);
                        }
                        if throttle.should_emit(Instant::now(), chunks_done == chunks_total) {
                            progress(UnpackProgress {
                                chunks_done: chunks_done.min(chunks_total),
                                chunks_total,
                                bytes_done: bytes_done.min(bytes_total),
                                bytes_total,
                                verifying_files: false,
                            });
                        }
                    }
                    cursor = batch_end;
                }
            }
            check_cancel(cancel)?;
            progress(UnpackProgress {
                chunks_done: chunks_done.min(chunks_total),
                chunks_total,
                bytes_done: bytes_done.min(bytes_total),
                bytes_total,
                verifying_files: true,
            });
            verify_assembled_files(install_directory, manifest, &handles, cancel)?;
            Ok((chunks_done, bytes_done))
        })?;
    check_cancel(cancel)?;

    let files_written = manifest
        .files
        .iter()
        .filter(|file| !file.is_directory)
        .count() as u64;
    Ok(UnpackSummary {
        chunks_verified: chunks_done.min(chunks_total),
        placements_written: manifest.placements_total,
        bytes_written: bytes_done.min(bytes_total),
        files_written,
        threads,
        elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::{BlockEncrypt, BlockEncryptMut};
    use cbc::Encryptor as CbcEncryptor;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Aes256CbcEnc = CbcEncryptor<Aes256>;

    const KEY: [u8; 32] = [0x42; 32];
    const IV: [u8; 16] = [0x24; 16];

    fn vzip_wrapper(plain: &[u8]) -> Vec<u8> {
        let mut options = lzma_rust2::LzmaOptions::with_preset(1);
        options.dict_size = 1 << 16;
        let mut writer = lzma_rust2::LzmaWriter::new_no_header(Vec::new(), &options, false)
            .expect("create raw LZMA writer");
        let properties = writer.props();
        writer.write_all(plain).expect("write LZMA input");
        let compressed = writer.finish().expect("finish LZMA stream");
        let mut wrapped = Vec::new();
        wrapped.extend_from_slice(b"VZa");
        wrapped.extend_from_slice(&0x1122_3344_u32.to_le_bytes());
        wrapped.push(properties);
        wrapped.extend_from_slice(&options.dict_size.to_le_bytes());
        wrapped.extend_from_slice(&compressed);
        wrapped.extend_from_slice(&crc32fast::hash(plain).to_le_bytes());
        wrapped.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        wrapped.extend_from_slice(b"zv");
        wrapped
    }

    fn zip_wrapper(plain: &[u8]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer
                .start_file("payload.bin", options)
                .expect("start synthetic ZIP payload");
            writer.write_all(plain).expect("write ZIP payload");
            writer.finish().expect("finish synthetic ZIP");
        }
        cursor.into_inner()
    }

    fn zstd_wrapper(plain: &[u8]) -> Vec<u8> {
        let compressed = zstd::bulk::compress(plain, 1).expect("compress synthetic Zstd payload");
        let mut wrapped = Vec::new();
        wrapped.extend_from_slice(b"VSZa");
        wrapped.extend_from_slice(&0_u32.to_le_bytes());
        wrapped.extend_from_slice(&compressed);
        wrapped.extend_from_slice(&crc32fast::hash(plain).to_le_bytes());
        wrapped.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        wrapped.extend_from_slice(&0_u32.to_le_bytes());
        wrapped.extend_from_slice(b"zsv");
        wrapped
    }

    fn encrypt_wrapper(plain: &[u8]) -> Vec<u8> {
        let encryptor = Aes256CbcEnc::new((&KEY).into(), (&IV).into());
        let body = encryptor.encrypt_padded_vec_mut::<Pkcs7>(plain);
        let aes = Aes256::new((&KEY).into());
        let mut first = aes::cipher::Block::<Aes256>::clone_from_slice(&IV);
        aes.encrypt_block(&mut first);
        let mut encrypted = first.to_vec();
        encrypted.extend_from_slice(&body);
        encrypted
    }

    fn cached_chunk(plain: &[u8], wrapper: fn(&[u8]) -> Vec<u8>) -> (String, Vec<u8>) {
        let sha = sha1_hex(plain);
        (sha, encrypt_wrapper(&wrapper(plain)))
    }

    fn write_cache(root: &Path, chunks: &[(&str, &[u8])]) -> PathBuf {
        let cache = root
            .join("mango-work")
            .join("depot")
            .join("230411")
            .join("chunk");
        fs::create_dir_all(&cache).unwrap();
        for (sha, encrypted) in chunks {
            fs::write(cache.join(sha), encrypted).unwrap();
        }
        cache
    }

    fn manifest_bytes(files: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "depot_id": 230411,
            "gid_manifest": 174676543101364914_u64,
            "filenames_encrypted": false,
            "files": files
        }))
        .unwrap()
    }

    fn regular_file(
        filename: &str,
        size: usize,
        sha: &str,
        chunks: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "filename": filename,
            "size": size,
            "flags": 0,
            "sha_content": sha,
            "chunks": chunks
        })
    }

    #[test]
    fn parallel_single_pass_unpacks_vzip_zip_zstd_into_multi_chunk_shared_files() {
        let root = tempfile::tempdir().unwrap();
        let alpha = b"OpenWF native VZip fixture: the quick bronze fox.\r\n".repeat(3_000);
        let beta = b"OpenWF native ZIP fixture: translucent beta lattice.\n".repeat(2_500);
        let gamma = b"OpenWF native Zstd fixture: multi-core sentinel.\n".repeat(2_000);
        let (alpha_sha, alpha_raw) = cached_chunk(&alpha, vzip_wrapper);
        let (beta_sha, beta_raw) = cached_chunk(&beta, zip_wrapper);
        let (gamma_sha, gamma_raw) = cached_chunk(&gamma, zstd_wrapper);
        assert!(alpha_raw.len() % 16 == 0);
        assert!(beta_raw.len() % 16 == 0);
        assert!(gamma_raw.len() % 16 == 0);
        let cache = write_cache(
            root.path(),
            &[
                (&alpha_sha, &alpha_raw),
                (&beta_sha, &beta_raw),
                (&gamma_sha, &gamma_raw),
            ],
        );
        let files = serde_json::json!([
            {
                "filename": "bin\\",
                "size": 0,
                "flags": 64
            },
            {
                "filename": "empty\\marker.bin",
                "size": 0,
                "flags": 0,
                "sha_content": sha1_hex(b"")
            },
            regular_file(
                "bin\\Alpha.pak",
                alpha.len() + beta.len() + gamma.len(),
                &sha1_hex(&[alpha.as_slice(), beta.as_slice(), gamma.as_slice()].concat()),
                serde_json::json!([
                    {"sha": alpha_sha, "offset": 0, "cb_original": alpha.len(), "cb_compressed": 1},
                    {"sha": beta_sha, "offset": alpha.len().to_string(), "cb_original": beta.len()},
                    {"sha": gamma_sha, "offset": (alpha.len() + beta.len()) as u64, "cb_original": gamma.len()}
                ])
            ),
            regular_file(
                "data\\Beta.pak",
                alpha.len() + beta.len() + gamma.len(),
                &sha1_hex(&[gamma.as_slice(), beta.as_slice(), alpha.as_slice()].concat()),
                serde_json::json!([
                    {"sha": gamma_sha.to_ascii_uppercase(), "offset": 0, "cb_original": gamma.len()},
                    {"sha": beta_sha, "offset": gamma.len(), "cb_original": beta.len()},
                    {"sha": alpha_sha, "offset": gamma.len() + beta.len(), "cb_original": alpha.len()}
                ])
            )
        ]);
        let manifest = parse_manifest(&manifest_bytes(files)).expect("valid synthetic manifest");
        for file in manifest
            .files
            .iter()
            .filter(|file| !file.file_placements.is_empty())
        {
            let mut expected_offset = 0_u64;
            for &(chunk_index, offset) in &file.file_placements {
                assert_eq!(
                    offset, expected_offset,
                    "each file is scheduled from byte zero in strict ascending order"
                );
                expected_offset += manifest.chunks[chunk_index].uncompressed_bytes;
            }
            assert_eq!(expected_offset, file.size);
        }
        let output = root.path().join("bases").join("230411-174676543101364914");
        let observed = Mutex::new(Vec::new());
        let summary = unpack_steam_base(&manifest, &KEY, &cache, &output, None, &|progress| {
            observed.lock().unwrap().push(progress)
        })
        .expect("native unpack succeeds");

        let expected_alpha = [alpha.as_slice(), beta.as_slice(), gamma.as_slice()].concat();
        let expected_beta = [gamma.as_slice(), beta.as_slice(), alpha.as_slice()].concat();
        assert_eq!(
            fs::read(output.join("bin").join("Alpha.pak")).unwrap(),
            expected_alpha
        );
        assert_eq!(
            fs::read(output.join("data").join("Beta.pak")).unwrap(),
            expected_beta
        );
        assert!(output.join("bin").is_dir());
        assert_eq!(
            fs::read(output.join("empty").join("marker.bin")).unwrap(),
            b""
        );
        let total = 2 * (alpha.len() + beta.len() + gamma.len()) as u64;
        assert_eq!(summary.bytes_written, total);
        assert_eq!(summary.placements_written, 6);
        assert_eq!(summary.chunks_verified, 3);
        assert_eq!(summary.files_written, 3);
        assert_eq!(
            summary.threads,
            std::thread::available_parallelism().unwrap().get()
        );

        let progress = observed.into_inner().unwrap();
        assert_eq!(progress.first().unwrap().bytes_done, 0);
        assert!(!progress.first().unwrap().verifying_files);
        assert_eq!(progress.last().unwrap().bytes_done, total);
        assert_eq!(progress.last().unwrap().chunks_done, 3);
        assert!(progress.last().unwrap().verifying_files);
        assert_eq!(
            progress
                .iter()
                .filter(|sample| sample.verifying_files)
                .count(),
            1,
            "assembly emits exactly one explicit transition into file verification"
        );
        assert!(
            progress
                .windows(2)
                .all(|pair| pair[0].bytes_done <= pair[1].bytes_done)
        );
        assert!(
            progress
                .iter()
                .all(|sample| sample.bytes_done <= sample.bytes_total)
        );
        let resumed = unpack_steam_base(&manifest, &KEY, &cache, &output, None, &|_| {})
            .expect("normal existing targets are pre-allocated again for resume");
        assert_eq!(resumed.bytes_written, total);
        assert_eq!(
            fs::read(output.join("bin").join("Alpha.pak")).unwrap(),
            expected_alpha
        );
        // All cached inputs survive a successful native unpack. The caller
        // prunes them only after the base is sealed with its completion record.
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 3);
    }

    #[test]
    fn progress_throttle_limits_regular_emissions_but_always_emits_final() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(start);
        assert!(!throttle.should_emit(start + Duration::from_millis(50), false));
        assert!(throttle.should_emit(start + Duration::from_millis(100), false));
        assert!(!throttle.should_emit(start + Duration::from_millis(199), false));
        assert!(throttle.should_emit(start + Duration::from_millis(200), false));
        assert!(!throttle.should_emit(start + Duration::from_millis(250), false));
        assert!(
            throttle.should_emit(start + Duration::from_millis(251), true),
            "the final chunk sample bypasses the interval"
        );
        assert!(!throttle.should_emit(start + Duration::from_millis(300), false));
    }

    #[test]
    fn zero_byte_files_accept_absent_empty_and_all_zero_digest_placeholders() {
        let real_empty_sha = sha1_hex(b"");
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([
            {"filename": "absent.bin", "size": 0, "flags": 0},
            {"filename": "empty-digest.bin", "size": 0, "flags": 0, "sha_content": ""},
            {"filename": "zero-placeholder.bin", "size": 0, "flags": 0, "sha_content": ZERO_SHA1},
            {"filename": "real-empty-hash.bin", "size": 0, "flags": 0, "sha_content": real_empty_sha}
        ])))
        .expect("all valid empty-file digest spellings are accepted");
        assert_eq!(manifest.files.len(), 4);
        assert!(manifest.files[0].sha_content.is_none());
        assert!(manifest.files[1].sha_content.is_none());
        assert!(manifest.files[2].sha_content.is_none());
        assert_eq!(
            manifest.files[3].sha_content.as_deref(),
            Some(real_empty_sha.as_str())
        );

        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("bases").join("empty-files");
        let progress = Mutex::new(Vec::new());
        let summary = unpack_steam_base(
            &manifest,
            &KEY,
            &root.path().join("no-chunks-required"),
            &output,
            None,
            &|sample| progress.lock().unwrap().push(sample),
        )
        .expect("empty targets are complete without a placeholder readback");
        assert_eq!(summary.files_written, 4);
        assert_eq!(summary.chunks_verified, 0);
        assert_eq!(summary.bytes_written, 0);
        for filename in [
            "absent.bin",
            "empty-digest.bin",
            "zero-placeholder.bin",
            "real-empty-hash.bin",
        ] {
            let metadata = fs::metadata(output.join(filename)).unwrap();
            assert!(metadata.is_file());
            assert_eq!(metadata.len(), 0, "{filename}");
        }
        let samples = progress.into_inner().unwrap();
        assert!(!samples.first().unwrap().verifying_files);
        assert!(samples.last().unwrap().verifying_files);
    }

    #[test]
    fn non_empty_files_still_require_a_real_nonzero_content_digest() {
        let zero_placeholder = parse_manifest(&manifest_bytes(serde_json::json!([{
            "filename": "payload.bin",
            "size": 1,
            "flags": 0,
            "sha_content": ZERO_SHA1
        }])))
        .expect_err("an all-zero placeholder must fall back rather than fail after unpack");
        assert!(
            zero_placeholder.is_unsupported_format(),
            "{zero_placeholder}"
        );
        let missing = parse_manifest(&manifest_bytes(serde_json::json!([{
            "filename": "payload.bin",
            "size": 1,
            "flags": 0
        }])))
        .expect_err("a real file digest is mandatory");
        assert!(missing.is_unsupported_format(), "{missing}");
    }

    #[test]
    fn hash_read_loop_stops_promptly_on_cancellation_between_buffers() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large-readback.bin");
        let size = (HASH_BUFFER_BYTES + 123) as u64;
        let writer = File::create(&path).unwrap();
        writer.set_len(size).unwrap();
        drop(writer);
        let file = File::open(&path).unwrap();
        let cancel = CancelFlag::new();
        let trigger = cancel.clone();
        let buffers = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&buffers);
        let error = hash_open_file_with_hook(&file, size, Some(&cancel), &path, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            trigger.request();
        })
        .expect_err("cancellation after the first MiB must stop the readback");
        assert!(matches!(error, SteamUnpackError::Cancelled), "{error}");
        assert_eq!(buffers.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn file_verification_transition_is_explicit_and_cancellable() {
        let root = tempfile::tempdir().unwrap();
        let plain = b"assembled before the post-unpack readback".repeat(100);
        let sha = sha1_hex(&plain);
        let (_, encrypted) = cached_chunk(&plain, vzip_wrapper);
        let cache = write_cache(root.path(), &[(sha.as_str(), &encrypted)]);
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([regular_file(
            "checked\\payload.bin",
            plain.len(),
            &sha1_hex(&plain),
            serde_json::json!([{"sha": sha, "offset": 0, "cb_original": plain.len()}])
        )])))
        .unwrap();
        let output = root.path().join("bases").join("cancel-during-readback");
        let cancel = CancelFlag::new();
        let trigger = cancel.clone();
        let observed = Mutex::new(Vec::new());
        let error = unpack_steam_base(&manifest, &KEY, &cache, &output, Some(&cancel), &|sample| {
            observed.lock().unwrap().push(sample);
            if sample.verifying_files {
                trigger.request();
            }
        })
        .expect_err("cancellation during file verification must be reported");
        assert!(matches!(error, SteamUnpackError::Cancelled), "{error}");
        assert_eq!(
            fs::read(output.join("checked").join("payload.bin")).unwrap(),
            plain
        );
        assert!(cache.join(&sha).is_file(), "cached chunks must be retained");
        let samples = observed.into_inner().unwrap();
        assert_eq!(
            samples
                .iter()
                .filter(|sample| sample.verifying_files)
                .count(),
            1
        );
        assert!(samples.last().unwrap().verifying_files);
        assert!(
            samples
                .windows(2)
                .all(|pair| pair[0].bytes_done <= pair[1].bytes_done)
        );
    }

    #[test]
    fn corrupt_chunk_is_deleted_while_other_cached_chunks_are_kept() {
        let root = tempfile::tempdir().unwrap();
        let alpha = b"A".repeat(8_192);
        let beta = b"B".repeat(8_192);
        let alpha_sha = sha1_hex(&alpha);
        let beta_sha = sha1_hex(&beta);
        // The cache entry named for alpha actually decrypts to valid beta
        // bytes. AES and decompression succeed, so this exercises the final
        // SHA-1 gate and deletion of exactly the mismatching cache entry.
        let (_, wrong_plaintext) = cached_chunk(&beta, vzip_wrapper);
        let (_, valid_beta) = cached_chunk(&beta, vzip_wrapper);
        let cache = write_cache(
            root.path(),
            &[(&alpha_sha, &wrong_plaintext), (&beta_sha, &valid_beta)],
        );
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([regular_file(
            "broken\\pair.bin",
            alpha.len() + beta.len(),
            &sha1_hex(&[alpha.as_slice(), beta.as_slice()].concat()),
            serde_json::json!([
                {"sha": alpha_sha, "offset": 0, "cb_original": alpha.len()},
                {"sha": beta_sha, "offset": alpha.len(), "cb_original": beta.len()}
            ])
        )])))
        .unwrap();
        let output = root.path().join("bases").join("broken");
        let error = unpack_steam_base(&manifest, &KEY, &cache, &output, None, &|_| {})
            .expect_err("digest mismatch must fail");
        match error {
            SteamUnpackError::CorruptChunk { sha, reason } => {
                assert_eq!(sha, alpha_sha);
                assert!(reason.contains("SHA-1 mismatch"), "{reason}");
            }
            other => panic!("expected CorruptChunk, got {other}"),
        }
        assert!(
            !cache.join(&alpha_sha).exists(),
            "only the corrupt entry is removed"
        );
        assert_eq!(fs::read(cache.join(&beta_sha)).unwrap(), valid_beta);
        assert!(!output.join(".openwf-base-complete.json").exists());
    }

    #[test]
    fn invalid_aes_or_compressed_bytes_are_corrupt_and_never_written_as_success() {
        let plain = b"authenticated payload".repeat(100);
        let key = KEY;
        let encrypted = encrypt_wrapper(&vzip_wrapper(&plain));
        let mut bad_padding = encrypted.clone();
        *bad_padding.last_mut().unwrap() ^= 0x5a;
        let err = verify_and_decode(&bad_padding, &key, plain.len() as u64, &sha1_hex(&plain))
            .expect_err("bad AES-CBC padding must be rejected");
        assert!(err.contains("padding") || err.contains("length"), "{err}");
        let mut bad_crc = vzip_wrapper(&plain);
        let crc_offset = bad_crc.len() - 10;
        bad_crc[crc_offset] ^= 0x01;
        let err = verify_and_decode(
            &encrypt_wrapper(&bad_crc),
            &key,
            plain.len() as u64,
            &sha1_hex(&plain),
        )
        .expect_err("bad VZip CRC must be rejected");
        assert!(err.contains("CRC32"), "{err}");
    }

    #[test]
    fn assembled_file_is_checked_against_its_own_content_digest() {
        let root = tempfile::tempdir().unwrap();
        let plain = b"valid chunk, deliberately wrong file-level expectation".repeat(100);
        let sha = sha1_hex(&plain);
        let (_, encrypted) = cached_chunk(&plain, vzip_wrapper);
        let cache = write_cache(root.path(), &[(&sha, &encrypted)]);
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([regular_file(
            "checked\\payload.bin",
            plain.len(),
            &sha1_hex(b"a different file"),
            serde_json::json!([{"sha": sha, "offset": 0, "cb_original": plain.len()}])
        )])))
        .unwrap();
        let error = unpack_steam_base(
            &manifest,
            &KEY,
            &cache,
            &root.path().join("bases").join("file-hash"),
            None,
            &|_| {},
        )
        .expect_err("file-level digest mismatch must fail");
        assert!(
            matches!(error, SteamUnpackError::FileIntegrity { .. }),
            "{error}"
        );
        assert!(
            cache.join(&sha).is_file(),
            "a valid chunk is not deleted because file-level assembly metadata disagreed"
        );
    }

    #[test]
    fn manifest_traversal_drive_and_symlink_entries_are_rejected() {
        for filename in [
            "../escape.bin",
            "..\\escape.bin",
            "nested/../../escape.bin",
            "C:\\escape.bin",
            "C:escape.bin",
            "/escape.bin",
            "\\\\server\\share\\escape.bin",
            "nested\\..\\escape.bin",
            "stream:alternate",
            "CON.txt",
        ] {
            let error = parse_manifest(&manifest_bytes(serde_json::json!([{
                "filename": filename,
                "size": 0,
                "flags": 0
            }])))
            .expect_err("unsafe path must fail before any target is prepared");
            assert!(
                matches!(error, SteamUnpackError::UnsafePath { .. }),
                "{filename}: {error}"
            );
        }
        for entry in [
            serde_json::json!({"filename": "link.bin", "size": 0, "flags": 512}),
            serde_json::json!({"filename": "link.bin", "size": 0, "flags": 0, "linktarget": "../outside"}),
        ] {
            let error = parse_manifest(&manifest_bytes(serde_json::json!([entry])))
                .expect_err("symlink entries must be rejected");
            assert!(
                matches!(error, SteamUnpackError::SymlinkEntry { .. }),
                "{error}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn existing_junction_in_target_is_refused_without_touching_its_destination() {
        let root = tempfile::tempdir().unwrap();
        let plain = b"junction traversal guard".repeat(100);
        let (sha, encrypted) = cached_chunk(&plain, vzip_wrapper);
        let cache = write_cache(root.path(), &[(&sha, &encrypted)]);
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([regular_file(
            "escape\\owned.bin",
            plain.len(),
            &sha1_hex(&plain),
            serde_json::json!([{"sha": sha, "offset": 0, "cb_original": plain.len()}])
        )])))
        .unwrap();
        let output = root.path().join("bases").join("junction-target");
        let outside = root.path().join("outside");
        fs::create_dir_all(&output).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let junction = output.join("escape");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run mklink /J");
        assert!(status.success(), "create junction fixture");
        let error = unpack_steam_base(&manifest, &KEY, &cache, &output, None, &|_| {})
            .expect_err("existing junction must be refused");
        assert!(
            matches!(error, SteamUnpackError::UnsafePath { .. }),
            "{error}"
        );
        assert!(!outside.join("owned.bin").exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        // Remove only the junction itself before TempDir cleans the fixture.
        fs::remove_dir(&junction).unwrap();
        assert!(outside.is_dir());
    }

    #[test]
    fn per_file_encryption_is_an_explicit_fallback_not_a_corrupt_chunk() {
        let error = parse_manifest(&manifest_bytes(serde_json::json!([{
            "filename": "sealed.bin",
            "size": 0,
            "flags": 4
        }])))
        .expect_err("per-file encryption is unsupported");
        assert!(error.is_unsupported_format(), "{error}");
        assert!(matches!(error, SteamUnpackError::UnsupportedFormat(_)));
        let missing_digest = parse_manifest(&manifest_bytes(serde_json::json!([{
            "filename": "sealed.bin",
            "size": 1,
            "flags": 0
        }])))
        .expect_err("file-level integrity is mandatory for non-empty native assembly");
        assert!(missing_digest.is_unsupported_format(), "{missing_digest}");
    }

    #[test]
    fn cooperative_cancellation_stops_workers_and_retains_every_cached_chunk() {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancelFlag::new();
        let mut plaintexts = Vec::new();
        let mut shas = Vec::new();
        let mut raw_chunks = Vec::new();
        for index in 0..40_u32 {
            let plain = format!(
                "unique cancellable chunk {index:04}: {}",
                "lorem ipsum dolor sit amet ".repeat(400 + index as usize)
            )
            .into_bytes();
            let (sha, raw) = cached_chunk(&plain, vzip_wrapper);
            shas.push(sha);
            raw_chunks.push(raw);
            plaintexts.push(plain);
        }
        let raw_refs: Vec<(&str, &[u8])> = shas
            .iter()
            .map(String::as_str)
            .zip(raw_chunks.iter().map(Vec::as_slice))
            .collect();
        let cache = write_cache(root.path(), &raw_refs);
        let combined: Vec<u8> = plaintexts.concat();
        let mut offset = 0_usize;
        let mut chunk_rows = Vec::new();
        for (sha, plain) in shas.iter().zip(&plaintexts) {
            chunk_rows.push(serde_json::json!({
                "sha": sha,
                "offset": offset,
                "cb_original": plain.len()
            }));
            offset += plain.len();
        }
        let reversed: Vec<u8> = plaintexts
            .iter()
            .rev()
            .flat_map(|plain| plain.iter())
            .copied()
            .collect();
        let mut reversed_offset = 0_usize;
        let mut reversed_rows = Vec::new();
        for (sha, plain) in shas.iter().zip(&plaintexts).rev() {
            reversed_rows.push(serde_json::json!({
                "sha": sha,
                "offset": reversed_offset,
                "cb_original": plain.len()
            }));
            reversed_offset += plain.len();
        }
        let manifest = parse_manifest(&manifest_bytes(serde_json::json!([
            regular_file(
                "many\\chunks.pak",
                combined.len(),
                &sha1_hex(&combined),
                serde_json::Value::Array(chunk_rows)
            ),
            regular_file(
                "many\\reversed-shared.pak",
                reversed.len(),
                &sha1_hex(&reversed),
                serde_json::Value::Array(reversed_rows)
            )
        ])))
        .unwrap();
        let output = root.path().join("bases").join("cancelled");
        let flag = cancel.clone();
        let error = unpack_steam_base(
            &manifest,
            &KEY,
            &cache,
            &output,
            Some(&cancel),
            &|progress| {
                if progress.chunks_done >= 1 {
                    flag.request();
                }
            },
        )
        .expect_err("cooperative cancellation must be reported");
        assert!(matches!(error, SteamUnpackError::Cancelled), "{error}");
        for sha in &shas {
            assert!(
                cache.join(sha).is_file(),
                "cancellation must retain cached chunk {sha}"
            );
        }
        assert!(!output.join(".openwf-base-complete.json").exists());
    }

    #[test]
    fn opening_an_existing_target_does_not_truncate_before_validation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("existing.bin");
        std::fs::write(&path, b"keep-until-validated").unwrap();
        let handle = open_existing_or_new_target(&path).expect("open existing target");
        assert_eq!(handle.metadata().unwrap().len(), 20);
        drop(handle);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"keep-until-validated",
            "opening must not truncate or modify the existing target"
        );
    }
}
