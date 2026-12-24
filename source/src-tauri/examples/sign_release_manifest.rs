//! Offline maintainer tool for OpenWF-Launcher release signing.
//!
//! Run from the repository root:
//!   cargo run --manifest-path source/src-tauri/Cargo.toml --example sign_release_manifest -- \
//!     keygen --key-id openwf-release-v1 --private-key <outside-repo-path> --public-key <outside-repo-path>
//!   cargo run --manifest-path source/src-tauri/Cargo.toml --example sign_release_manifest -- \
//!     sign --private-key <outside-repo-path> --key-id <id> --version 0.2.0 \
//!       --asset <built-exe> --release-notes-file <notes.txt> [--output <manifest.json>]
//!
//! The private key is never generated automatically. Only an explicit `keygen`
//! invocation creates one, and its output path is refused when it resolves
//! inside this repository. The `sign` command reads an existing offline key.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{SecondsFormat, Utc};
use ed25519_dalek::{Signer, SigningKey};
use openwf_core::updates::{
    CHANNEL_STABLE, PLATFORM_WINDOWS_X64, PRODUCT_ID, RELEASE_MANIFEST_SCHEMA_VERSION,
    ReleaseAsset, ReleaseManifest, SignedReleaseEnvelope, TrustedUpdateKey,
};
use rand_core::OsRng;
use sha2::{Digest, Sha256};

const DEFAULT_OUTPUT: &str = "openwf-launcher-release.json";
const DEFAULT_KEY_ID: &str = "openwf-release-v1";

fn usage() -> &'static str {
    "Usage:\n  sign_release_manifest keygen [--key-id <id>] --private-key <outside-repo-path> --public-key <outside-repo-path>\n  sign_release_manifest sign --private-key <outside-repo-path> --key-id <id> --version <X.Y.Z> --asset <built.exe> [--url <https-url>] [--release-notes <text> | --release-notes-file <path>] [--published-at <RFC3339>] [--min-windows-version <text>] [--output <path>]"
}

fn parse_args() -> Result<(String, HashMap<String, String>), String> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or_else(|| usage().to_owned())?;
    let mut values = HashMap::new();
    while let Some(flag) = args.next() {
        if !flag.starts_with("--") {
            return Err(format!(
                "Unexpected positional argument {flag:?}.\n{}",
                usage()
            ));
        }
        let value = args
            .next()
            .ok_or_else(|| format!("{flag} requires a value.\n{}", usage()))?;
        if values.insert(flag.clone(), value).is_some() {
            return Err(format!("{flag} was supplied more than once."));
        }
    }
    Ok((command, values))
}

fn allowed_flag(flag: &str, allowed: &[&str]) -> Result<(), String> {
    if allowed.contains(&flag) {
        Ok(())
    } else {
        Err(format!("Unknown option {flag}.\n{}", usage()))
    }
}

fn repository_root() -> Result<PathBuf, String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .ancestors()
        .nth(2)
        .ok_or_else(|| "Could not locate the repository root.".to_owned())?;
    fs::canonicalize(root).map_err(|error| format!("Resolve repository root: {error}"))
}

/// Resolve an existing or not-yet-created user path without requiring the leaf
/// to exist. The nearest existing ancestor is canonicalized so `..` and
/// junctions cannot hide a path inside the repository.
fn resolve_user_path(value: &str, label: &str) -> Result<PathBuf, String> {
    let input = PathBuf::from(value);
    if input.as_os_str().is_empty() {
        return Err(format!("{label} path must not be empty."));
    }
    if input
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "{label} path must not contain '.' or '..' components."
        ));
    }
    let absolute = if input.is_absolute() {
        input
    } else {
        std::env::current_dir()
            .map_err(|error| format!("Read current directory: {error}"))?
            .join(input)
    };
    let mut cursor = absolute.clone();
    let mut missing = Vec::new();
    while !cursor.exists() {
        let name = cursor
            .file_name()
            .ok_or_else(|| format!("{label} path has no usable file name."))?
            .to_os_string();
        missing.push(name);
        if !cursor.pop() {
            return Err(format!("{label} path has no existing ancestor."));
        }
    }
    let mut resolved = fs::canonicalize(&cursor)
        .map_err(|error| format!("Resolve {label} ancestor {}: {error}", cursor.display()))?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn outside_repository(value: &str, label: &str) -> Result<PathBuf, String> {
    let resolved = resolve_user_path(value, label)?;
    let repository = repository_root()?;
    if resolved.starts_with(&repository) {
        return Err(format!(
            "{label} must be outside the repository ({}) so signing material is never committed. Resolved path: {}",
            repository.display(),
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut text, "{byte:02x}");
    }
    text
}

fn decode_private_key(text: &str) -> Result<[u8; 32], String> {
    let trimmed = text.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("The offline Ed25519 private key file must contain exactly 64 hexadecimal characters (32 raw key bytes).".to_owned());
    }
    let nibble = |byte: u8| -> u8 {
        match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => 0,
        }
    };
    let hex_bytes = trimmed.as_bytes();
    let mut key_bytes = [0_u8; 32];
    for (index, output) in key_bytes.iter_mut().enumerate() {
        let high = nibble(hex_bytes[index * 2]);
        let low = nibble(hex_bytes[index * 2 + 1]);
        *output = (high << 4) | low;
    }
    Ok(key_bytes)
}

fn write_new_file(path: &Path, bytes: &[u8], label: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Create {label} parent folder: {error}"))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            format!(
                "Create {label} {} without overwriting: {error}",
                path.display()
            )
        })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("Write {label} {}: {error}", path.display()))
}

fn keygen(mut options: HashMap<String, String>) -> Result<(), String> {
    let allowed = ["--key-id", "--private-key", "--public-key"];
    for flag in options.keys() {
        allowed_flag(flag, &allowed)?;
    }
    let key_id = options
        .remove("--key-id")
        .unwrap_or_else(|| DEFAULT_KEY_ID.to_owned());
    if key_id.trim().is_empty() || key_id.chars().any(char::is_control) {
        return Err("--key-id must be a non-empty printable identifier.".to_owned());
    }
    let private_arg = options
        .remove("--private-key")
        .ok_or_else(|| format!("keygen requires --private-key.\n{}", usage()))?;
    let public_arg = options
        .remove("--public-key")
        .ok_or_else(|| format!("keygen requires --public-key.\n{}", usage()))?;
    let private_path = outside_repository(&private_arg, "private signing key")?;
    let public_path = outside_repository(&public_arg, "public signing key")?;
    if private_path == public_path {
        return Err("Private and public key paths must be different files.".to_owned());
    }
    if private_path.exists() || public_path.exists() {
        return Err("Refusing to overwrite an existing key file. Choose new paths to protect offline key custody.".to_owned());
    }
    // Key material is generated only by this explicit maintainer command.
    let signing_key = SigningKey::generate(&mut OsRng);
    let public_key = signing_key.verifying_key();
    let private_text = format!("{}\n", hex_encode(signing_key.as_bytes()));
    let public_text = format!("{}\n", STANDARD.encode(public_key.to_bytes()));
    write_new_file(
        &private_path,
        private_text.as_bytes(),
        "private signing key",
    )?;
    write_new_file(&public_path, public_text.as_bytes(), "public signing key")?;
    let entry = TrustedUpdateKey {
        key_id,
        public_key_base64: STANDARD.encode(public_key.to_bytes()),
        status: openwf_core::updates::TrustedUpdateKeyStatus::Active,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&entry)
            .map_err(|error| format!("Serialize public key entry: {error}"))?
    );
    eprintln!(
        "Private key written to {}. Keep it offline and never commit, upload, or pass it in CI secrets. Public key written to {}.",
        private_path.display(),
        public_path.display()
    );
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("Open asset {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("Read asset {}: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn default_asset_url(version: &str, file_name: &str) -> Result<String, String> {
    let mut url =
        reqwest::Url::parse("https://github.com/andomort/OpenWF-Launcher/releases/download")
            .map_err(|error| format!("Build release asset URL: {error}"))?;
    url.path_segments_mut()
        .map_err(|_| "Build release asset URL path.".to_owned())?
        .push(&format!("v{version}"))
        .push(file_name);
    Ok(url.to_string())
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Output manifest path has no parent folder.".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Create manifest output folder: {error}"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Output manifest file name is not valid UTF-8.".to_owned())?;
    let temporary = parent.join(format!("{file_name}.writing"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("Create temporary signed manifest: {error}"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("Write temporary signed manifest: {error}"))?;
    drop(file);
    if path.exists() {
        fs::remove_file(path).map_err(|error| {
            format!(
                "Replace previous signed manifest {}: {error}",
                path.display()
            )
        })?;
    }
    fs::rename(&temporary, path)
        .map_err(|error| format!("Commit signed manifest {}: {error}", path.display()))
}

fn sign(mut options: HashMap<String, String>) -> Result<(), String> {
    let allowed = [
        "--private-key",
        "--key-id",
        "--version",
        "--asset",
        "--url",
        "--release-notes",
        "--release-notes-file",
        "--published-at",
        "--min-windows-version",
        "--output",
    ];
    for flag in options.keys() {
        allowed_flag(flag, &allowed)?;
    }
    let private_arg = options
        .remove("--private-key")
        .ok_or_else(|| format!("sign requires --private-key.\n{}", usage()))?;
    let private_path = outside_repository(&private_arg, "private signing key")?;
    let private_text = fs::read_to_string(&private_path).map_err(|error| {
        format!(
            "Read offline private key {}: {error}",
            private_path.display()
        )
    })?;
    let secret = decode_private_key(&private_text)?;
    let signing_key = SigningKey::from_bytes(&secret);
    let key_id = options
        .remove("--key-id")
        .ok_or_else(|| format!("sign requires --key-id.\n{}", usage()))?;
    let version = options
        .remove("--version")
        .ok_or_else(|| format!("sign requires --version.\n{}", usage()))?;
    let asset_arg = options
        .remove("--asset")
        .ok_or_else(|| format!("sign requires --asset.\n{}", usage()))?;
    let asset_path = PathBuf::from(&asset_arg);
    let metadata = fs::metadata(&asset_path)
        .map_err(|error| format!("Inspect built asset {}: {error}", asset_path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "Asset {} is not a regular file.",
            asset_path.display()
        ));
    }
    let size_bytes = metadata.len();
    let file_name = asset_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Asset file name must be valid UTF-8.".to_owned())?
        .to_owned();
    let sha256 = sha256_file(&asset_path)?;
    let url = options
        .remove("--url")
        .map_or_else(|| default_asset_url(&version, &file_name), Ok)?;
    let release_notes = match (
        options.remove("--release-notes"),
        options.remove("--release-notes-file"),
    ) {
        (Some(_), Some(_)) => {
            return Err("Use either --release-notes or --release-notes-file, not both.".to_owned());
        }
        (Some(text), None) => text,
        (None, Some(path)) => fs::read_to_string(&path)
            .map_err(|error| format!("Read release notes file {path}: {error}"))?,
        (None, None) => format!("OpenWF-Launcher v{version}."),
    };
    let published_at = options
        .remove("--published-at")
        .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true));
    let min_windows_version = options.remove("--min-windows-version");
    let output = options
        .remove("--output")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_OUTPUT));
    let manifest = ReleaseManifest {
        schema_version: RELEASE_MANIFEST_SCHEMA_VERSION,
        product: PRODUCT_ID.to_owned(),
        channel: CHANNEL_STABLE.to_owned(),
        version,
        published_at,
        release_notes,
        min_windows_version,
        asset: ReleaseAsset {
            platform: PLATFORM_WINDOWS_X64.to_owned(),
            file_name,
            url,
            size_bytes,
            sha256,
        },
    };
    manifest
        .validate_static()
        .map_err(|error| format!("Release manifest policy rejected the inputs: {error}"))?;
    // Sign the exact UTF-8 bytes stored in the envelope. No canonicalization or
    // re-serialization is needed by the launcher verifier.
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|error| format!("Serialize manifest payload: {error}"))?;
    let signature = signing_key.sign(manifest_json.as_bytes());
    let envelope = SignedReleaseEnvelope {
        schema_version: RELEASE_MANIFEST_SCHEMA_VERSION,
        key_id,
        signature_base64: STANDARD.encode(signature.to_bytes()),
        manifest_json,
    };
    let mut output_bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|error| format!("Serialize signed release envelope: {error}"))?;
    output_bytes.push(b'\n');
    write_output(&output, &output_bytes)?;
    eprintln!(
        "Signed OpenWF-Launcher v{} ({} bytes, SHA-256 {}) to {}.",
        manifest.version,
        manifest.asset.size_bytes,
        manifest.asset.sha256,
        output.display()
    );
    Ok(())
}

fn main() {
    let result = parse_args().and_then(|(command, options)| match command.as_str() {
        "keygen" => keygen(options),
        "sign" => sign(options),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("Unknown command {other:?}.\n{}", usage())),
    });
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::default_asset_url;

    #[test]
    fn default_asset_url_has_no_double_slash_before_the_version() {
        assert_eq!(
            default_asset_url("0.1.0", "openwf-launcher.exe").unwrap(),
            "https://github.com/andomort/OpenWF-Launcher/releases/download/v0.1.0/openwf-launcher.exe"
        );
    }
}
