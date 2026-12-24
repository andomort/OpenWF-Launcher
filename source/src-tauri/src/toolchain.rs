//! Single, version-independent setup-tool policy bundled with the launcher.
//!
//! Tool URLs, digests, cache paths, and WIM handler metadata live here so
//! preparation and WIM acquisition read one policy instead of selecting pins
//! from a game-version recipe. The JSON is embedded at compile time.

use std::fmt;
use std::path::Path;

use serde::Deserialize;

const TOOLCHAIN_JSON: &str = include_str!("../resources/toolchain.json");
pub const TOOLCHAIN_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolchainPolicy {
    pub schema_version: u32,
    pub seven_zip_executable: String,
    pub seven_zip: SevenZipPolicy,
    pub sideloadify: DownloadPolicy,
    pub bootstrapper: DownloadPolicy,
    pub wimlib: WimlibPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DownloadPolicy {
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub destination: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WimlibPolicy {
    pub archive: DownloadPolicy,
    pub extract_directory: String,
    pub executable: PinnedCacheFile,
    pub library: PinnedCacheFile,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PinnedCacheFile {
    pub file_name: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SevenZipPolicy {
    /// Official standalone extractor used only during bootstrap. It stays in
    /// the runtime download cache rather than being staged with the tools.
    pub bootstrap_extractor: DownloadPolicy,
    /// Official 7-Zip package extracted without running its installer.
    pub archive: DownloadPolicy,
    pub extract_directory: String,
    pub executable: PinnedCacheFile,
    pub library: PinnedCacheFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainError {
    message: String,
}

impl ToolchainError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ToolchainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ToolchainError {}

impl ToolchainPolicy {
    /// Parse and validate the embedded schema-1 setup-tool policy.
    pub fn load() -> Result<Self, ToolchainError> {
        let policy: Self = serde_json::from_str(TOOLCHAIN_JSON).map_err(|error| {
            ToolchainError::new(format!(
                "The bundled toolchain policy is not valid JSON: {error}"
            ))
        })?;
        policy.validate()?;
        Ok(policy)
    }

    /// Launcher-root-relative path of the WIM handler executable in an install plan.
    pub fn wimlib_executable_cache_path(&self) -> String {
        format!(
            "{}\\{}",
            self.wimlib.extract_directory.trim_end_matches(['\\', '/']),
            self.wimlib.executable.file_name
        )
    }

    fn validate(&self) -> Result<(), ToolchainError> {
        if self.schema_version != TOOLCHAIN_SCHEMA_VERSION {
            return Err(ToolchainError::new(format!(
                "Toolchain policy schema {} is unsupported; expected {}.",
                self.schema_version, TOOLCHAIN_SCHEMA_VERSION
            )));
        }
        validate_cache_path("7-Zip executable", &self.seven_zip_executable)?;
        validate_download(
            "7-Zip bootstrap extractor",
            &self.seven_zip.bootstrap_extractor,
        )?;
        validate_download("7-Zip archive", &self.seven_zip.archive)?;
        validate_cache_path(
            "7-Zip extraction directory",
            &self.seven_zip.extract_directory,
        )?;
        validate_file_name("7-Zip executable", &self.seven_zip.executable.file_name)?;
        validate_sha256("7-Zip executable", &self.seven_zip.executable.sha256)?;
        validate_file_name("7-Zip library", &self.seven_zip.library.file_name)?;
        validate_sha256("7-Zip library", &self.seven_zip.library.sha256)?;
        let seven_zip_path = format!(
            "{}\\{}",
            self.seven_zip
                .extract_directory
                .trim_end_matches(['\\', '/']),
            self.seven_zip.executable.file_name
        );
        if !seven_zip_path.eq_ignore_ascii_case(&self.seven_zip_executable) {
            return Err(ToolchainError::new(
                "sevenZipExecutable must match the pinned 7-Zip extraction directory and file name.",
            ));
        }
        validate_download("Sideloadify", &self.sideloadify)?;
        validate_download("Bootstrapper", &self.bootstrapper)?;
        validate_download("wimlib archive", &self.wimlib.archive)?;
        validate_cache_path(
            "wimlib extraction directory",
            &self.wimlib.extract_directory,
        )?;
        validate_file_name("wimlib executable", &self.wimlib.executable.file_name)?;
        validate_sha256("wimlib executable", &self.wimlib.executable.sha256)?;
        validate_file_name("wimlib library", &self.wimlib.library.file_name)?;
        validate_sha256("wimlib library", &self.wimlib.library.sha256)?;
        validate_cache_path(
            "wimlib executable plan path",
            &self.wimlib_executable_cache_path(),
        )?;
        Ok(())
    }
}

/// Load the embedded, schema-checked setup-tool policy.
pub fn load_toolchain_policy() -> Result<ToolchainPolicy, ToolchainError> {
    ToolchainPolicy::load()
}

fn verify_pinned_tool_file(path: &Path, expected_sha256: &str, label: &str) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("{label} is missing: {}", path.display()));
    }
    crate::runtime_provision::verify_sha256(path, expected_sha256, label)
}

fn verify_seven_zip_tool_files(
    executable: &Path,
    executable_sha256: &str,
    library_file_name: &str,
    library_sha256: &str,
) -> Result<(), String> {
    verify_pinned_tool_file(executable, executable_sha256, "7-Zip executable")?;
    let library = executable.with_file_name(library_file_name);
    if library.exists() {
        verify_pinned_tool_file(&library, library_sha256, "7-Zip library")?;
    }
    Ok(())
}

/// Strict production verification for the maintained `7z.exe` and, when
/// present beside it, its matching `7z.dll` against `toolchain.json`.
pub(crate) fn verify_seven_zip_tool_strict(executable: &Path) -> Result<(), String> {
    let policy = load_toolchain_policy().map_err(|error| error.to_string())?;
    verify_seven_zip_tool_files(
        executable,
        &policy.seven_zip.executable.sha256,
        &policy.seven_zip.library.file_name,
        &policy.seven_zip.library.sha256,
    )
}

/// Verify the maintained 7-Zip toolchain. Production always enforces the
/// bundled policy hashes. Unit tests may invoke the developer machine's local
/// 7-Zip only at the exact path returned by `legacy_fixes::test_seven_zip()`;
/// every other path still goes through the strict policy check.
#[cfg(not(test))]
pub(crate) fn verify_seven_zip_tool(executable: &Path) -> Result<(), String> {
    verify_seven_zip_tool_strict(executable)
}

#[cfg(test)]
pub(crate) fn verify_seven_zip_tool(executable: &Path) -> Result<(), String> {
    let local = crate::legacy_fixes::test_seven_zip();
    let matches_local = executable == local
        || match (executable.canonicalize(), local.canonicalize()) {
            (Ok(candidate), Ok(allowed)) => candidate == allowed,
            _ => false,
        };
    if matches_local {
        return Ok(());
    }
    verify_seven_zip_tool_strict(executable)
}

fn validate_download(label: &str, download: &DownloadPolicy) -> Result<(), ToolchainError> {
    let url = reqwest::Url::parse(&download.url)
        .map_err(|error| ToolchainError::new(format!("{label} URL is invalid: {error}")))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(ToolchainError::new(format!(
            "{label} URL must be an absolute HTTPS address."
        )));
    }
    if download.size_bytes == 0 {
        return Err(ToolchainError::new(format!(
            "{label} must declare a non-zero download size."
        )));
    }
    validate_sha256(label, &download.sha256)?;
    validate_cache_path(label, &download.destination)
}

fn validate_sha256(label: &str, digest: &str) -> Result<(), ToolchainError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ToolchainError::new(format!(
            "{label} SHA-256 must be 64 hexadecimal characters."
        )));
    }
    Ok(())
}

fn validate_file_name(label: &str, file_name: &str) -> Result<(), ToolchainError> {
    let mut parts = file_name.split(['/', '\\']);
    let only = parts.next();
    if only.is_none_or(|part| part.is_empty() || part == "." || part == "..")
        || parts.next().is_some()
        || file_name.contains([':', '\0'])
    {
        return Err(ToolchainError::new(format!(
            "{label} must be a plain file name."
        )));
    }
    Ok(())
}

/// Cache paths are relative and use only normal path segments on every platform.
pub(crate) fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains([':', '\0'])
        && path
            .split(['/', '\\'])
            .all(|component| !component.is_empty() && component != "." && component != "..")
}

fn validate_cache_path(label: &str, path: &str) -> Result<(), ToolchainError> {
    if !is_safe_relative_path(path) || Path::new(path).is_absolute() {
        return Err(ToolchainError::new(format!(
            "{label} path must stay relative to the launcher root."
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{TOOLCHAIN_SCHEMA_VERSION, is_safe_relative_path, load_toolchain_policy};

    #[test]
    fn bundled_toolchain_policy_is_version_independent_and_pinned() {
        let policy = load_toolchain_policy().expect("valid bundled toolchain policy");
        assert_eq!(policy.schema_version, TOOLCHAIN_SCHEMA_VERSION);
        assert_eq!(policy.seven_zip_executable, r"Launcher\tools\7z\7z.exe");
        assert_eq!(
            policy.seven_zip.bootstrap_extractor.url,
            "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe"
        );
        assert_eq!(policy.seven_zip.bootstrap_extractor.size_bytes, 600_064);
        assert_eq!(
            policy.seven_zip.bootstrap_extractor.sha256,
            "e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc"
        );
        assert_eq!(
            policy.seven_zip.bootstrap_extractor.destination,
            r"Launcher\cache\runtime-download\7zr.exe"
        );
        assert_eq!(
            policy.seven_zip.archive.url,
            "https://github.com/ip7z/7zip/releases/download/26.06/7z2606-x64.exe"
        );
        assert_eq!(policy.seven_zip.archive.size_bytes, 1_659_704);
        assert_eq!(
            policy.seven_zip.archive.sha256.to_ascii_lowercase(),
            "9b697f65ecc2d9b0152f5ee96d72dde522a7827690349d9307935dacf40f42ec"
        );
        assert_eq!(policy.seven_zip.executable.file_name, "7z.exe");
        assert_eq!(policy.seven_zip.library.file_name, "7z.dll");
        assert!(policy.seven_zip.executable.sha256.len() == 64);
        assert!(policy.seven_zip.library.sha256.len() == 64);
        assert_eq!(
            policy.sideloadify.destination,
            r"Launcher\tools\sideloadify\sideloadify-cli.exe"
        );
        assert_eq!(
            policy.wimlib_executable_cache_path(),
            r"Launcher\tools\wimlib\unpacked\wimlib-imagex.exe"
        );
        assert_eq!(
            policy.bootstrapper.destination,
            r"OpenWF-Core\Bootstrapper\dwmapi.dll"
        );
        assert!(policy.sideloadify.url.starts_with("https://"));
        assert!(policy.bootstrapper.url.starts_with("https://"));
        assert!(policy.wimlib.archive.url.starts_with("https://"));
    }

    #[test]
    fn bootstrap_extractor_validation_rejects_untrusted_or_unsafe_policies() {
        let policy = load_toolchain_policy().expect("valid bundled toolchain policy");
        policy
            .validate()
            .expect("bundled bootstrap extractor is valid");

        let mut invalid = policy.clone();
        invalid.seven_zip.bootstrap_extractor.url =
            "http://github.com/ip7z/7zip/releases/download/26.06/7zr.exe".to_owned();
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("7-Zip bootstrap extractor URL")
        );

        let mut invalid = policy.clone();
        invalid.seven_zip.bootstrap_extractor.size_bytes = 0;
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("7-Zip bootstrap extractor must declare a non-zero download size")
        );

        let mut invalid = policy.clone();
        invalid.seven_zip.bootstrap_extractor.sha256 = "not-a-sha256".to_owned();
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("7-Zip bootstrap extractor SHA-256")
        );

        let mut invalid = policy.clone();
        invalid.seven_zip.bootstrap_extractor.destination = r"..\7zr.exe".to_owned();
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("7-Zip bootstrap extractor path must stay relative to the launcher root")
        );
    }

    #[test]
    fn cache_paths_reject_escape_and_non_normal_segments() {
        for good in [
            r"Launcher\tools\7z\7z.exe",
            "Launcher/tools/sideloadify/sideloadify-cli.exe",
            r"Launcher\tools\wimlib\unpacked\wimlib-imagex.exe",
        ] {
            assert!(is_safe_relative_path(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            r"..\outside",
            r"a\..\b",
            r"a\\b",
            "a//b",
            r"C:\x",
            "/root",
            r"\\server\share\x",
            "a\0b",
        ] {
            assert!(!is_safe_relative_path(bad), "{bad}");
        }
    }

    #[test]
    fn pinned_tool_digest_verification_accepts_matching_and_rejects_mismatched_files() {
        let root = tempfile::tempdir().unwrap();
        let tool = root.path().join("tool.exe");
        std::fs::write(&tool, b"pinned tool bytes").unwrap();
        let digest = crate::runtime_provision::sha256_file(&tool).unwrap();
        super::verify_pinned_tool_file(&tool, &digest, "test tool").unwrap();
        assert!(
            super::verify_pinned_tool_file(&tool, &"0".repeat(64), "test tool").is_err(),
            "mismatched digest must be rejected"
        );
        assert!(
            super::verify_pinned_tool_file(&root.path().join("missing.exe"), &digest, "test tool")
                .is_err(),
            "missing file must be rejected"
        );
    }

    #[test]
    fn strict_seven_zip_verification_rejects_tampered_exe_and_dll_hashes() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("7z.exe");
        let dll = root.path().join("7z.dll");
        std::fs::write(&exe, b"fake 7z executable").unwrap();
        std::fs::write(&dll, b"fake 7z library").unwrap();
        let exe_digest = crate::runtime_provision::sha256_file(&exe).unwrap();
        let dll_digest = crate::runtime_provision::sha256_file(&dll).unwrap();
        let verify = |exe_hash: &str, dll_hash: &str| {
            super::verify_seven_zip_tool_files(&exe, exe_hash, "7z.dll", dll_hash)
        };
        verify(&exe_digest, &dll_digest).expect("temporary matching tool files verify");
        assert!(
            verify(&"0".repeat(64), &dll_digest).is_err(),
            "mismatched 7z.exe digest must be rejected"
        );
        assert!(
            verify(&exe_digest, &"0".repeat(64)).is_err(),
            "mismatched 7z.dll digest must be rejected"
        );
        std::fs::remove_file(&dll).unwrap();
        verify(&exe_digest, &"0".repeat(64)).expect("absent 7z.dll is allowed");
        std::fs::write(&dll, b"tampered library again").unwrap();
        assert!(
            super::verify_seven_zip_tool_strict(&exe).is_err(),
            "strict policy verification must reject a non-policy executable"
        );
        let other_temp_exe = root.path().join("other-7z.exe");
        std::fs::write(&other_temp_exe, b"not the developer local 7z").unwrap();
        assert!(
            super::verify_seven_zip_tool(&other_temp_exe).is_err(),
            "test-only local-tool allowance must not accept arbitrary paths"
        );
        let local = crate::legacy_fixes::test_seven_zip();
        super::verify_seven_zip_tool(&local).expect("developer local 7-Zip is allowed in tests");
    }
}
