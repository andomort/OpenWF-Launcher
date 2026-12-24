use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::DateTime;
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::file_names::is_windows_reserved_device_name;

pub const RELEASE_MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const PRODUCT_ID: &str = "openwf-launcher";
pub const CHANNEL_STABLE: &str = "stable";
pub const PLATFORM_WINDOWS_X64: &str = "windows-x64";
pub const APP_UPDATE_SHA256_LENGTH: usize = 64;

const ALLOWED_ASSET_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_RELEASE_NOTES_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateVerificationError {
    pub code: &'static str,
    pub message: String,
}

impl UpdateVerificationError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for UpdateVerificationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for UpdateVerificationError {}

/// Strict numeric `major.minor.patch` version used by the launcher channel.
///
/// Prerelease tags, build metadata, a leading `v`, missing components, and
/// leading zeroes are rejected instead of being interpreted loosely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReleaseVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl ReleaseVersion {
    pub fn parse(value: &str) -> Result<Self, UpdateVerificationError> {
        let mut parts = value.split('.');
        let major = parse_component(value, parts.next())?;
        let minor = parse_component(value, parts.next())?;
        let patch = parse_component(value, parts.next())?;
        if parts.next().is_some() {
            return Err(UpdateVerificationError::new(
                "manifest_version_invalid",
                format!("Release version {value:?} must have exactly X.Y.Z numeric components."),
            ));
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

fn parse_component(whole: &str, component: Option<&str>) -> Result<u64, UpdateVerificationError> {
    let invalid = || {
        UpdateVerificationError::new(
            "manifest_version_invalid",
            format!("Release version {whole:?} must be strict numeric X.Y.Z semver."),
        )
    };
    let component = component.ok_or_else(invalid)?;
    if component.is_empty()
        || !component.bytes().all(|byte| byte.is_ascii_digit())
        || (component.len() > 1 && component.starts_with('0'))
    {
        return Err(invalid());
    }
    component.parse::<u64>().map_err(|_| invalid())
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl FromStr for ReleaseVersion {
    type Err = UpdateVerificationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseAsset {
    pub platform: String,
    pub file_name: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub product: String,
    pub channel: String,
    pub version: String,
    pub published_at: String,
    pub release_notes: String,
    #[serde(default)]
    pub min_windows_version: Option<String>,
    pub asset: ReleaseAsset,
}

impl ReleaseManifest {
    /// Validate every authenticated field policy without comparing versions.
    pub fn validate_static(&self) -> Result<(), UpdateVerificationError> {
        if self.schema_version != RELEASE_MANIFEST_SCHEMA_VERSION {
            return Err(UpdateVerificationError::new(
                "manifest_schema_unsupported",
                format!(
                    "Unsupported release manifest schema {}; expected {RELEASE_MANIFEST_SCHEMA_VERSION}.",
                    self.schema_version
                ),
            ));
        }
        if self.product != PRODUCT_ID {
            return Err(UpdateVerificationError::new(
                "manifest_product_mismatch",
                format!(
                    "Release manifest is for {:?}, not {PRODUCT_ID:?}.",
                    self.product
                ),
            ));
        }
        if self.channel != CHANNEL_STABLE {
            return Err(UpdateVerificationError::new(
                "manifest_channel_unsupported",
                format!(
                    "Release manifest channel {:?} is not supported; only {CHANNEL_STABLE:?} is accepted.",
                    self.channel
                ),
            ));
        }
        ReleaseVersion::parse(&self.version)?;
        if DateTime::parse_from_rfc3339(&self.published_at).is_err() {
            return Err(UpdateVerificationError::new(
                "manifest_published_at_invalid",
                "Release manifest publishedAt must be an RFC 3339 timestamp.",
            ));
        }
        if self.release_notes.len() > MAX_RELEASE_NOTES_BYTES {
            return Err(UpdateVerificationError::new(
                "manifest_release_notes_invalid",
                "Release notes exceed the supported 64 KiB limit.",
            ));
        }
        if let Some(minimum) = &self.min_windows_version
            && (minimum.trim().is_empty()
                || minimum.len() > 64
                || minimum.chars().any(char::is_control))
        {
            return Err(UpdateVerificationError::new(
                "manifest_min_windows_version_invalid",
                "Release manifest minWindowsVersion is invalid.",
            ));
        }
        if self.asset.platform != PLATFORM_WINDOWS_X64 {
            return Err(UpdateVerificationError::new(
                "manifest_platform_mismatch",
                format!(
                    "Release asset platform {:?} is not {PLATFORM_WINDOWS_X64:?}.",
                    self.asset.platform
                ),
            ));
        }
        validate_asset_file_name(&self.asset.file_name)?;
        validate_asset_url(&self.asset.url)?;
        if self.asset.size_bytes == 0 {
            return Err(UpdateVerificationError::new(
                "manifest_asset_size_invalid",
                "Release asset sizeBytes must be greater than zero.",
            ));
        }
        validate_sha256(&self.asset.sha256)?;
        Ok(())
    }
}

fn validate_sha256(value: &str) -> Result<(), UpdateVerificationError> {
    if value.len() != APP_UPDATE_SHA256_LENGTH
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(UpdateVerificationError::new(
            "manifest_sha256_invalid",
            "Release asset sha256 must contain exactly 64 hexadecimal characters.",
        ));
    }
    Ok(())
}

fn validate_asset_file_name(name: &str) -> Result<(), UpdateVerificationError> {
    let invalid = || {
        UpdateVerificationError::new(
            "manifest_asset_filename_invalid",
            "Release asset fileName must be a plain Windows executable file name.",
        )
    };
    if name.is_empty()
        || name.len() > 240
        || name != name.trim()
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.chars().any(char::is_control)
        || name.chars().any(|character| {
            matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        })
        || !name.to_ascii_lowercase().ends_with(".exe")
    {
        return Err(invalid());
    }
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    if is_windows_reserved_device_name(name) || is_windows_reserved_device_name(stem) {
        return Err(invalid());
    }
    Ok(())
}

/// Accept only HTTPS URLs on the project's release hosting allowlist.
///
/// Debug and test builds additionally accept a literal `http://127.0.0.1`
/// asset for loopback integration tests. Release builds compile that exception
/// out and never accept plain HTTP or another host.
pub fn validate_asset_url(value: &str) -> Result<(), UpdateVerificationError> {
    let invalid = |detail: &str| {
        UpdateVerificationError::new(
            "manifest_asset_url_invalid",
            format!("Release asset URL {detail}."),
        )
    };
    let url = Url::parse(value).map_err(|_| invalid("is not a valid absolute URL"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("must not contain credentials"));
    }
    if url.fragment().is_some() {
        return Err(invalid("must not contain a fragment"));
    }
    if url
        .port()
        .is_some_and(|port| port != 443 && url.scheme() == "https")
    {
        return Err(invalid("must use the default HTTPS port"));
    }
    let host = url.host_str().unwrap_or_default();
    let loopback_trial =
        cfg!(any(debug_assertions, test)) && url.scheme() == "http" && host == "127.0.0.1";
    if loopback_trial {
        return Ok(());
    }
    if url.scheme() != "https" {
        return Err(invalid("must use HTTPS"));
    }
    if !ALLOWED_ASSET_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(invalid(
            "must use github.com, objects.githubusercontent.com, or release-assets.githubusercontent.com",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignedReleaseEnvelope {
    pub schema_version: u32,
    pub key_id: String,
    pub signature_base64: String,
    /// The exact UTF-8 bytes covered by the detached Ed25519 signature.
    pub manifest_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustedUpdateKeyStatus {
    Active,
    Retiring,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedUpdateKey {
    pub key_id: String,
    pub public_key_base64: String,
    pub status: TrustedUpdateKeyStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedUpdateKeys {
    pub keys: Vec<TrustedUpdateKey>,
}

impl TrustedUpdateKeys {
    pub fn parse(json: &str) -> Result<Self, UpdateVerificationError> {
        let keys: Self = serde_json::from_str(json).map_err(|error| {
            UpdateVerificationError::new(
                "trusted_keys_invalid",
                format!("Trusted update key resource is invalid: {error}"),
            )
        })?;
        keys.validate()?;
        Ok(keys)
    }

    pub fn validate(&self) -> Result<(), UpdateVerificationError> {
        let mut seen = std::collections::HashSet::new();
        for key in &self.keys {
            if key.key_id.is_empty()
                || key.key_id.len() > 128
                || key.key_id != key.key_id.trim()
                || key.key_id.chars().any(char::is_control)
            {
                return Err(UpdateVerificationError::new(
                    "trusted_keys_invalid",
                    "A trusted update key has an invalid keyId.",
                ));
            }
            if !seen.insert(key.key_id.as_str()) {
                return Err(UpdateVerificationError::new(
                    "trusted_keys_invalid",
                    format!(
                        "Trusted update key ID {:?} appears more than once.",
                        key.key_id
                    ),
                ));
            }
            let decoded = STANDARD
                .decode(key.public_key_base64.as_bytes())
                .map_err(|_| {
                    UpdateVerificationError::new(
                        "trusted_keys_invalid",
                        format!("Trusted update key {:?} is not valid base64.", key.key_id),
                    )
                })?;
            let bytes: [u8; 32] = decoded.try_into().map_err(|_| {
                UpdateVerificationError::new(
                    "trusted_keys_invalid",
                    format!(
                        "Trusted update key {:?} must decode to a 32-byte Ed25519 public key.",
                        key.key_id
                    ),
                )
            })?;
            VerifyingKey::from_bytes(&bytes).map_err(|_| {
                UpdateVerificationError::new(
                    "trusted_keys_invalid",
                    format!(
                        "Trusted update key {:?} is not a valid Ed25519 public key.",
                        key.key_id
                    ),
                )
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ReleaseVersion, validate_asset_file_name, validate_asset_url};

    #[test]
    fn release_versions_are_strict_numeric_x_y_z_and_order_numerically() {
        let older = ReleaseVersion::parse("0.9.9").unwrap();
        let newer = ReleaseVersion::parse("0.10.0").unwrap();
        assert!(newer > older);
        assert_eq!(newer.to_string(), "0.10.0");
        for invalid in [
            "",
            "v0.2.0",
            "0.2",
            "0.2.0.1",
            "0.2.0-beta",
            "0.2.0+build",
            "01.2.0",
            "0.02.0",
            "0.2.00",
            "a.b.c",
        ] {
            assert!(
                ReleaseVersion::parse(invalid).is_err(),
                "{invalid:?} must fail"
            );
        }
    }

    #[test]
    fn asset_urls_are_https_and_limited_to_release_hosts() {
        for valid in [
            "https://github.com/andomort/OpenWF-Launcher/releases/download/v0.2.0/OpenWF-Launcher.exe",
            "https://objects.githubusercontent.com/github-production-release-asset/example?token=abc",
            "https://release-assets.githubusercontent.com/github-production-release-asset/example",
        ] {
            assert!(
                validate_asset_url(valid).is_ok(),
                "{valid} should be allowed"
            );
        }
        for invalid in [
            "http://github.com/andomort/OpenWF-Launcher/releases/download/v0.2.0/a.exe",
            "http://objects.githubusercontent.com/file.exe",
            "https://example.com/OpenWF-Launcher.exe",
            "https://github.com.evil.example/file.exe",
            "https://raw.githubusercontent.com/andomort/OpenWF-Launcher/main/a.exe",
            "https://user:pass@github.com/file.exe",
            "https://github.com:444/file.exe",
            "https://github.com/file.exe#fragment",
            "file:///C:/OpenWF-Launcher.exe",
            "not a url",
        ] {
            assert!(
                validate_asset_url(invalid).is_err(),
                "{invalid:?} must fail"
            );
        }
        assert!(validate_asset_url("http://127.0.0.1:8080/payload.exe").is_ok());
    }

    #[test]
    fn asset_filenames_cannot_escape_staging_or_use_windows_reserved_names() {
        for valid in ["OpenWF-Launcher.exe", "launcher-0.2.0.EXE"] {
            assert!(validate_asset_file_name(valid).is_ok());
        }
        for invalid in [
            "",
            "../OpenWF.exe",
            "nested/OpenWF.exe",
            r"nested\OpenWF.exe",
            "C:OpenWF.exe",
            "OpenWF.txt",
            "OpenWF.exe ",
            "CON.exe",
            "nul.EXE",
            "CON .exe",
            "nul.foo.exe",
            "COM1.exe",
            "LPT9.EXE",
            "OpenWF.exe.",
        ] {
            assert!(
                validate_asset_file_name(invalid).is_err(),
                "{invalid:?} must fail"
            );
        }
    }
}
