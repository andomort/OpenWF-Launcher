//! Stage 3 user-installation handoff and non-destructive completed-folder import.
//!
//! The launcher never embeds a torrent engine or contacts trackers. Magnet
//! links come only from the local catalog and are handed to Windows. A
//! completed folder chosen by the user is validated, copied into the work
//! scratch area, fixed in staging, recorded with an integrity manifest, and
//! atomically renamed into `Games\<version>`; the source download is opened
//! read-only.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use openwf_core::catalog::{CatalogEntry, CatalogKind};
use openwf_core::recipes::{BootstrapperDll, capabilities_for_game_version, parse_magnet_uri};
use serde::{Deserialize, Serialize};
use tauri::State;

use crate::CREATE_NO_WINDOW;
use crate::catalog_service::CatalogService;
use crate::download::{DownloadError, DownloadRequest, download};
use crate::install_service::InstallObserver;
use crate::installed_manifest::{
    INSTALL_KIND_USER_IMPORT, INSTALLED_MANIFEST_FILE, load_manifest,
    record_optional_patch_applied, verify_installed,
};
use crate::jobs::{JobError, JobHandle, JobManager, JobView};
use crate::layout::LauncherLayout;
use crate::session_service::{
    AppPaths, SessionCommandError, SessionManager, ensure_configured, validate_instance_id,
};
use crate::update_service::MAINTENANCE_LOCK;

const USER_INSTALL_FIXES_JSON: &str = include_str!("../resources/user-install-fixes.json");
pub const USER_INSTALL_FIXES_SCHEMA_VERSION: u32 = 1;
const THIRTY_TWO_BITSTRAPPER_URL: &str =
    "https://github.com/Sainan/32-bitstrapper/releases/download/0.2.0/32-bitstrapper.7z";
const THIRTY_TWO_BITSTRAPPER_SIZE: u64 = 766_456;
const THIRTY_TWO_BITSTRAPPER_SHA256: &str =
    "7ba183539cb8a909e37484ba636d07e9ab45f46fee3b1e1637931282a1ffd346";
const ENGLISH_PATCH_51_ID: &str = "5.1.0-english-patch";
const ENGLISH_PATCH_51_LABEL: &str = "5.1.0 English patch";
const ENGLISH_PATCH_51_URL: &str =
    "https://about.openwf.io/supplementals/5.1.0%20hacky%20english%20patch.7z";
const ENGLISH_PATCH_51_SIZE: u64 = 264_705;
const ENGLISH_PATCH_51_SHA256: &str =
    "42b9e83f156dbcc2a326b8e003bfdf7d4aadd5e61abe29a4a18d72492c0f6dde";
const ENGLISH_PATCH_51_CACHE_FILE: &str = r"fixes\5.1.0-hacky-english-patch.7z";
const ENGLISH_PATCH_51_DESTINATION: &str = "Cache.Windows";
const ENGLISH_PATCH_51_FILES: [(&str, u64, &str, bool); 3] = [
    (
        "H.Misc_ru.cache",
        439_243,
        "16b4e677a6bbc24c0954feee686cbfb40dd75b0b5956fc0b49db874daa138319",
        true,
    ),
    (
        "H.Misc_ru.toc",
        19_496,
        "7240d46af97e833f0f8024b5c32699508e1d4233606d82184f288d9d36ec7e48",
        true,
    ),
    (
        "README.txt",
        180,
        "2a5dc697e32c87ec5746232a1b3a348269459be14e666fdb5a98941a9d6f3444",
        false,
    ),
];
const PARTIAL_DOWNLOAD_MARKERS: [&str; 6] =
    [".!qb", ".part", ".bc!", ".utpart", ".!ut", ".crdownload"];
const REQUIRED_UNSUPPORTED_IDS: [&str; 1] = ["cafe:19.0.3"];
const COPY_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UserInstallPolicy {
    schema_version: u32,
    pub(crate) special_runtimes: Vec<SpecialRuntime>,
    unsupported: Vec<UnsupportedUserRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SpecialRuntime {
    pub(crate) stable_id: String,
    pub(crate) version: String,
    pub(crate) label: String,
    pub(crate) executable_name: String,
    pub(crate) bootstrapper_dll: Option<String>,
    #[serde(default)]
    pub(crate) archive: Option<SpecialRuntimeArchive>,
    #[serde(default)]
    pub(crate) files: Vec<SpecialRuntimeFile>,
    #[serde(default)]
    pub(crate) launch_arguments: Vec<String>,
    #[serde(default)]
    pub(crate) server_fallback_build_label: Option<String>,
    #[serde(default)]
    pub(crate) optional_english_patch: Option<OptionalEnglishPatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SpecialRuntimeArchive {
    pub(crate) url: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
    pub(crate) cache_file: String,
    pub(crate) extract_directory: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SpecialRuntimeFile {
    pub(crate) name: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OptionalEnglishPatch {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
    pub(crate) cache_file: String,
    pub(crate) layout: OptionalEnglishPatchLayout,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OptionalEnglishPatchLayout {
    pub(crate) destination: String,
    pub(crate) files: Vec<OptionalEnglishPatchFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OptionalEnglishPatchFile {
    pub(crate) path: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
    /// False marks the bundled README as verify-only scratch content.
    pub(crate) deploy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UnsupportedUserRow {
    stable_id: String,
    reason: String,
}

static EMBEDDED_POLICY: OnceLock<Result<UserInstallPolicy, String>> = OnceLock::new();

pub(crate) fn policy() -> Result<&'static UserInstallPolicy, String> {
    match EMBEDDED_POLICY.get_or_init(|| UserInstallPolicy::from_json(USER_INSTALL_FIXES_JSON)) {
        Ok(policy) => Ok(policy),
        Err(error) => Err(error.clone()),
    }
}

impl UserInstallPolicy {
    pub(crate) fn from_json(json: &str) -> Result<Self, String> {
        let policy: Self = serde_json::from_str(json)
            .map_err(|error| format!("user-install-fixes.json is invalid: {error}"))?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != USER_INSTALL_FIXES_SCHEMA_VERSION {
            return Err(format!(
                "unsupported user-install-fixes schema {}",
                self.schema_version
            ));
        }
        let mut special_ids = HashSet::new();
        for runtime in &self.special_runtimes {
            validate_identifier("special runtime stable ID", &runtime.stable_id)?;
            if !runtime.stable_id.starts_with("user:") {
                return Err("special runtime must target a user installation".to_owned());
            }
            validate_identifier("special runtime version", &runtime.version)?;
            if !special_ids.insert(runtime.stable_id.as_str()) {
                return Err(format!(
                    "user-install-fixes.json repeats stable ID {}",
                    runtime.stable_id
                ));
            }
            if runtime.label.trim().is_empty() {
                return Err("special runtime label is empty".to_owned());
            }
            if let Some(patch) = &runtime.optional_english_patch {
                validate_optional_english_patch(runtime, patch)?;
            }
            validate_file_name("special runtime executable", &runtime.executable_name)?;
            let mut file_names = HashSet::new();
            for file in &runtime.files {
                validate_file_name("special runtime file", &file.name)?;
                if !file_names.insert(file.name.to_ascii_lowercase()) {
                    return Err(format!("special runtime repeats file {}", file.name));
                }
                if file.size_bytes == 0 {
                    return Err(format!("special runtime file {} has zero size", file.name));
                }
                validate_sha256("special runtime file", &file.sha256)?;
            }
            match (
                &runtime.bootstrapper_dll,
                &runtime.archive,
                runtime.files.is_empty(),
            ) {
                (Some(bootstrapper), Some(archive), false) => {
                    validate_file_name("special runtime Bootstrapper", bootstrapper)?;
                    validate_special_archive(archive)?;
                    if !file_names.contains(&bootstrapper.to_ascii_lowercase()) {
                        return Err(
                            "special runtime Bootstrapper must be one of its extracted files"
                                .to_owned(),
                        );
                    }
                }
                (None, None, true) => {
                    if runtime.executable_name != "Warframe.exe" {
                        return Err(
                            "launch-only special runtime must launch Warframe.exe".to_owned()
                        );
                    }
                    if runtime.launch_arguments.is_empty() {
                        return Err(
                            "launch-only special runtime needs explicit launch arguments"
                                .to_owned(),
                        );
                    }
                    if runtime.server_fallback_build_label.is_none() {
                        return Err(
                            "launch-only special runtime needs a server fallback build label"
                                .to_owned(),
                        );
                    }
                }
                _ => {
                    return Err(
                        "special runtime must declare either a Bootstrapper, archive and files, or none of them"
                            .to_owned(),
                    );
                }
            }
            if !runtime.launch_arguments.is_empty() {
                validate_special_launch_arguments(&runtime.launch_arguments)?;
            }
            if let Some(label) = &runtime.server_fallback_build_label {
                validate_server_fallback_label(label)?;
            }
        }
        let mut unsupported_ids = HashSet::new();
        for row in &self.unsupported {
            validate_identifier("unsupported stable ID", &row.stable_id)?;
            if !row.stable_id.starts_with("user:") && !row.stable_id.starts_with("cafe:") {
                return Err("unsupported row must be a user or Café installation".to_owned());
            }
            if !unsupported_ids.insert(row.stable_id.as_str()) {
                return Err(format!(
                    "user-install-fixes.json repeats unsupported stable ID {}",
                    row.stable_id
                ));
            }
            if special_ids.contains(row.stable_id.as_str()) {
                return Err(format!(
                    "{} cannot be both supported and unsupported",
                    row.stable_id
                ));
            }
            if row.reason.trim().is_empty() || row.reason.len() > 512 {
                return Err(format!(
                    "{} needs a concise unsupported reason",
                    row.stable_id
                ));
            }
        }
        for required in REQUIRED_UNSUPPORTED_IDS {
            if !unsupported_ids.contains(required) {
                return Err(format!("{required} must remain explicitly Unsupported"));
            }
        }
        Ok(())
    }

    pub(crate) fn special_runtime_for(
        &self,
        stable_id: &str,
        version: &str,
    ) -> Result<Option<&SpecialRuntime>, String> {
        let Some(runtime) = self
            .special_runtimes
            .iter()
            .find(|runtime| runtime.stable_id == stable_id)
        else {
            return Ok(None);
        };
        if runtime.version != version {
            return Err(format!(
                "special runtime {} targets {}, but the catalog row is {version}",
                runtime.stable_id, runtime.version
            ));
        }
        Ok(Some(runtime))
    }

    pub(crate) fn optional_english_patch_for(
        &self,
        stable_id: &str,
        version: &str,
    ) -> Result<Option<&OptionalEnglishPatch>, String> {
        let Some(runtime) = self
            .special_runtimes
            .iter()
            .find(|runtime| runtime.stable_id == stable_id)
        else {
            return Ok(None);
        };
        if runtime.version != version {
            return Err(format!(
                "special runtime {} targets {}, but the catalog row is {version}",
                runtime.stable_id, runtime.version
            ));
        }
        Ok(runtime.optional_english_patch.as_ref())
    }

    fn unsupported(&self, stable_id: &str) -> Option<&UnsupportedUserRow> {
        self.unsupported
            .iter()
            .find(|row| row.stable_id == stable_id)
    }
}

pub(crate) fn special_runtime_for(
    stable_id: &str,
    version: &str,
) -> Result<Option<&'static SpecialRuntime>, String> {
    policy()?.special_runtime_for(stable_id, version)
}

pub(crate) fn optional_english_patch_for(
    stable_id: &str,
    version: &str,
) -> Result<Option<&'static OptionalEnglishPatch>, String> {
    policy()?.optional_english_patch_for(stable_id, version)
}

pub(crate) fn server_fallback_build_label(
    stable_id: &str,
    version: &str,
) -> Result<Option<String>, String> {
    Ok(special_runtime_for(stable_id, version)?
        .and_then(|runtime| runtime.server_fallback_build_label.clone()))
}

fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 96
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':'))
    {
        return Err(format!("{label} is invalid: {value:?}"));
    }
    Ok(())
}

fn validate_file_name(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', ':', '\0'])
        || value.chars().any(char::is_control)
    {
        return Err(format!("{label} must be a plain file name: {value:?}"));
    }
    Ok(())
}

fn validate_sha256(label: &str, value: &str) -> Result<(), String> {
    if value.len() != 64
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        || value.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(format!(
            "{label} SHA-256 must be 64 lowercase hexadecimal characters"
        ));
    }
    Ok(())
}

fn validate_special_launch_arguments(arguments: &[String]) -> Result<(), String> {
    for argument in arguments {
        if argument.trim().is_empty() {
            return Err("special runtime launch argument is empty".to_owned());
        }
        let expanded = argument
            .replace("{httpPort}", "")
            .replace("{language}", "")
            .replace("{fullscreen}", "");
        if expanded.contains(['{', '}']) {
            return Err(
                "special runtime launch arguments may use only {httpPort}, {language}, and {fullscreen}"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

fn validate_server_fallback_label(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value.ends_with('/')
        || value.starts_with('/')
        || value.contains("//")
        || value.contains("..")
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
    {
        return Err("special runtime server fallback build label is unsafe".to_owned());
    }
    Ok(())
}

fn validate_safe_cache_relative(label: &str, value: &str) -> Result<(), String> {
    if !value.starts_with("fixes\\")
        || !crate::toolchain::is_safe_relative_path(value)
        || Path::new(value).is_absolute()
    {
        return Err(format!("{label} must stay below Launcher\\cache\\fixes"));
    }
    Ok(())
}

fn validate_special_archive(archive: &SpecialRuntimeArchive) -> Result<(), String> {
    let url = reqwest::Url::parse(&archive.url)
        .map_err(|error| format!("special runtime archive URL: {error}"))?;
    if archive.url != THIRTY_TWO_BITSTRAPPER_URL
        || archive.size_bytes != THIRTY_TWO_BITSTRAPPER_SIZE
        || archive.sha256 != THIRTY_TWO_BITSTRAPPER_SHA256
        || url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("special runtime archive URL is not the pinned official release".to_owned());
    }
    validate_sha256("special runtime archive", &archive.sha256)?;
    validate_safe_cache_relative("special runtime archive cache", &archive.cache_file)?;
    if !archive.cache_file.to_ascii_lowercase().ends_with(".7z") {
        return Err("special runtime archive cache must be a .7z file".to_owned());
    }
    validate_safe_cache_relative(
        "special runtime extracted cache",
        &archive.extract_directory,
    )?;
    Ok(())
}

fn validate_optional_patch_layout(layout: &OptionalEnglishPatchLayout) -> Result<(), String> {
    if layout.destination != "gameRoot" && layout.destination != "Cache.Windows" {
        return Err(
            "optional English patch destination must be gameRoot or Cache.Windows".to_owned(),
        );
    }
    if layout.files.is_empty() || layout.files.len() > 64 {
        return Err("optional English patch layout has an invalid file count".to_owned());
    }
    let mut paths = HashSet::new();
    let mut deployable = 0_usize;
    for file in &layout.files {
        if !crate::toolchain::is_safe_relative_path(&file.path)
            || file.path.contains('\\')
            || Path::new(&file.path).is_absolute()
            || file
                .path
                .split('/')
                .any(openwf_core::file_names::is_windows_reserved_device_name)
        {
            return Err(format!(
                "optional English patch layout contains an unsafe path {:?}",
                file.path
            ));
        }
        if !paths.insert(file.path.to_ascii_lowercase()) {
            return Err(format!(
                "optional English patch layout repeats or case-collides {}",
                file.path
            ));
        }
        if file.size_bytes == 0 {
            return Err(format!(
                "optional English patch member {} has zero size",
                file.path
            ));
        }
        validate_sha256("optional English patch member", &file.sha256)?;
        if file.deploy {
            deployable += 1;
        }
    }
    if deployable == 0 {
        return Err("optional English patch layout must deploy at least one file".to_owned());
    }
    Ok(())
}

fn validate_optional_english_patch(
    runtime: &SpecialRuntime,
    patch: &OptionalEnglishPatch,
) -> Result<(), String> {
    if runtime.stable_id != "user:5.1.0" || runtime.version != "5.1.0" {
        return Err("optional English patch is only verified for user:5.1.0".to_owned());
    }
    if patch.id != ENGLISH_PATCH_51_ID
        || patch.label != ENGLISH_PATCH_51_LABEL
        || patch.url != ENGLISH_PATCH_51_URL
        || patch.size_bytes != ENGLISH_PATCH_51_SIZE
        || patch.sha256 != ENGLISH_PATCH_51_SHA256
        || patch.cache_file != ENGLISH_PATCH_51_CACHE_FILE
        || patch.layout.destination != ENGLISH_PATCH_51_DESTINATION
    {
        return Err(
            "optional English patch does not match the verified 5.1.0 asset pin".to_owned(),
        );
    }
    let url = reqwest::Url::parse(&patch.url)
        .map_err(|error| format!("optional English patch URL: {error}"))?;
    if url.scheme() != "https"
        || url.host_str() != Some("about.openwf.io")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("optional English patch URL is not the pinned public asset".to_owned());
    }
    validate_identifier("optional English patch ID", &patch.id)?;
    validate_sha256("optional English patch archive", &patch.sha256)?;
    validate_safe_cache_relative("optional English patch archive cache", &patch.cache_file)?;
    if !patch.cache_file.to_ascii_lowercase().ends_with(".7z") {
        return Err("optional English patch archive cache must be a .7z file".to_owned());
    }
    validate_optional_patch_layout(&patch.layout)?;
    if patch.layout.files.len() != ENGLISH_PATCH_51_FILES.len() {
        return Err("optional English patch layout does not match its verified members".to_owned());
    }
    for (file, expected) in patch.layout.files.iter().zip(ENGLISH_PATCH_51_FILES) {
        if file.path != expected.0
            || file.size_bytes != expected.1
            || file.sha256 != expected.2
            || file.deploy != expected.3
        {
            return Err(format!(
                "optional English patch member {} does not match its verified layout",
                file.path
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserImportReadinessIssue {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

fn unsupported_message(entry: &CatalogEntry, row: &UnsupportedUserRow) -> String {
    if entry.notes.trim().is_empty() {
        row.reason.clone()
    } else {
        format!("{} Archive note: {}", row.reason, entry.notes)
    }
}

/// Read-only readiness decision shared by Versions and the import command.
pub(crate) fn user_import_readiness_issue(
    entry: &CatalogEntry,
) -> Result<Option<UserImportReadinessIssue>, String> {
    if entry.kind != CatalogKind::UserInstallation {
        return Ok(None);
    }
    let policy = policy()?;
    if let Some(row) = policy.unsupported(&entry.stable_id) {
        return Ok(Some(UserImportReadinessIssue {
            code: "userInstallUnsupported",
            message: unsupported_message(entry, row),
        }));
    }
    let raw = entry
        .magnet_uri
        .as_deref()
        .filter(|value| !value.trim().is_empty());
    let Some(raw) = raw else {
        return Ok(Some(UserImportReadinessIssue {
            code: "userInstallMagnetMissing",
            message: format!(
                "Warframe {} does not list a magnet link, so it cannot be handed to a BitTorrent client or imported.",
                entry.version_text
            ),
        }));
    };
    let has_magnet_scheme = raw
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
        && raw.as_bytes().get(7) == Some(&b'?');
    if !has_magnet_scheme || raw.chars().any(char::is_control) {
        return Ok(Some(UserImportReadinessIssue {
            code: "userInstallMagnetInvalid",
            message: format!(
                "Warframe {} has a malformed magnet link. Refresh the archive before importing it.",
                entry.version_text
            ),
        }));
    }
    match parse_magnet_uri(raw) {
        Ok(_) => Ok(None),
        Err(error) => Ok(Some(UserImportReadinessIssue {
            code: "userInstallMagnetInvalid",
            message: format!(
                "Warframe {} has a malformed magnet link: {error}",
                entry.version_text
            ),
        })),
    }
}

fn validate_importable_entry(entry: &CatalogEntry) -> Result<(), SessionCommandError> {
    let embedded = policy().map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    if let Some(row) = embedded.unsupported(&entry.stable_id) {
        return Err(SessionCommandError::new(
            "userInstallUnsupported",
            unsupported_message(entry, row),
            false,
        ));
    }
    if entry.kind != CatalogKind::UserInstallation {
        return Err(SessionCommandError::new(
            "user_import_not_user_installation",
            "Only user-installation catalog rows can use downloaded-folder import.",
            false,
        ));
    }
    let issue = user_import_readiness_issue(entry).map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    if let Some(issue) = issue {
        return Err(SessionCommandError::new(issue.code, issue.message, false));
    }
    Ok(())
}

#[cfg(windows)]
fn open_magnet_in_default_handler(uri: &str) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }
    let verb = wide(OsStr::new("open"));
    let file = wide(OsStr::new(uri));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        return Ok(());
    }
    let detail = unsafe { std::io::Error::from_raw_os_error(GetLastError() as i32).to_string() };
    Err(detail)
}

#[cfg(not(windows))]
fn open_magnet_in_default_handler(_uri: &str) -> Result<(), String> {
    Err("Opening magnet links is supported on Windows only.".to_owned())
}

fn open_magnet_link_with<F>(
    catalog_id: &str,
    entries: &[CatalogEntry],
    opener: F,
) -> Result<(), SessionCommandError>
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let entry = entries
        .iter()
        .find(|entry| entry.stable_id == catalog_id)
        .ok_or_else(|| {
            SessionCommandError::new(
                "magnet_catalog_missing",
                "That build is not present in the current local catalog.",
                false,
            )
        })?;
    if entry.kind != CatalogKind::UserInstallation {
        return Err(SessionCommandError::new(
            "magnet_not_user_installation",
            "Only user-installation catalog rows provide a magnet handoff.",
            false,
        ));
    }
    if let Some(row) = policy()
        .map_err(|error| {
            SessionCommandError::new(
                "user_import_policy_invalid",
                format!("The user-installation policy is invalid: {error}"),
                false,
            )
        })?
        .unsupported(&entry.stable_id)
    {
        return Err(SessionCommandError::new(
            "user_install_unsupported",
            unsupported_message(entry, row),
            false,
        ));
    }
    let raw = entry
        .magnet_uri
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            SessionCommandError::new(
                "magnet_uri_missing",
                "This catalog row does not contain a magnet link.",
                false,
            )
        })?;
    let has_magnet_scheme = raw
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:"))
        && raw.as_bytes().get(7) == Some(&b'?');
    if !has_magnet_scheme || raw.chars().any(char::is_control) {
        return Err(SessionCommandError::new(
            "magnet_uri_invalid",
            "The catalog magnet link is malformed and was not opened.",
            false,
        ));
    }
    parse_magnet_uri(raw).map_err(|error| {
        SessionCommandError::new(
            "magnet_uri_invalid",
            format!("The catalog magnet link is malformed: {error}"),
            false,
        )
    })?;
    opener(raw).map_err(|detail| SessionCommandError {
        code: "magnet_open_failed".to_owned(),
        message: "Windows couldn’t open the magnet link in your default BitTorrent client."
            .to_owned(),
        detail: Some(detail),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

/// Open only a validated magnet link from the local catalog in the user's
/// registered BitTorrent client. The frontend never supplies a URI.
#[tauri::command]
pub fn open_magnet_link(
    catalog_id: String,
    catalog: State<'_, Arc<CatalogService>>,
) -> Result<(), SessionCommandError> {
    let view = catalog.current_view();
    open_magnet_link_with(&catalog_id, &view.entries, open_magnet_in_default_handler)
}

/// Native picker for the completed Warframe download folder.
#[tauri::command]
pub async fn pick_user_install_folder(
    window: tauri::Window,
) -> Result<Option<String>, SessionCommandError> {
    let Some(selected) = rfd::AsyncFileDialog::new()
        .set_title("Choose downloaded Warframe folder")
        .set_parent(&window)
        .pick_folder()
        .await
    else {
        return Ok(None);
    };
    Ok(Some(selected.path().to_string_lossy().into_owned()))
}

#[derive(Debug, Clone)]
pub(crate) struct ImportToolInput {
    pub(crate) source: PathBuf,
    pub(crate) expected_sha256: String,
    pub(crate) expected_size: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct ImportHotfixInput {
    pub(crate) source: PathBuf,
    pub(crate) expected_sha256: String,
    pub(crate) size_bytes: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct UserImportContext<'a> {
    pub(crate) policy: &'a UserInstallPolicy,
    pub(crate) bootstrapper: Option<ImportToolInput>,
    pub(crate) sideloadify: Option<ImportToolInput>,
    pub(crate) seven_zip: Option<ImportToolInput>,
    pub(crate) hotfix: Option<ImportHotfixInput>,
}

#[derive(Debug, Clone)]
pub(crate) struct UserImportTarget {
    pub(crate) executable_name: String,
    pub(crate) bootstrapper_dll: Option<String>,
    pub(crate) sideload_required: bool,
}

fn resolve_user_import_target(
    entry: &CatalogEntry,
    policy: &UserInstallPolicy,
) -> Result<UserImportTarget, SessionCommandError> {
    validate_importable_entry(entry)?;
    let special = policy
        .special_runtime_for(&entry.stable_id, &entry.version_text)
        .map_err(|error| SessionCommandError::new("user_import_policy_invalid", error, false))?;
    let capabilities = capabilities_for_game_version(&entry.version_text);
    if let Some(runtime) = special {
        return Ok(UserImportTarget {
            executable_name: runtime.executable_name.clone(),
            bootstrapper_dll: runtime.bootstrapper_dll.clone(),
            sideload_required: false,
        });
    }
    let bootstrapper_dll = capabilities
        .bootstrapper_dll
        .map(BootstrapperDll::file_name)
        .ok_or_else(|| {
            SessionCommandError::new(
                "user_import_capabilities_unavailable",
                "The launcher cannot determine the Bootstrapper required by this build version.",
                false,
            )
        })?;
    Ok(UserImportTarget {
        executable_name: openwf_core::recipes::GAME_EXECUTABLE.to_owned(),
        bootstrapper_dll: Some(bootstrapper_dll.to_owned()),
        sideload_required: capabilities.sideload_required == Some(true),
    })
}

fn cache_relative_path(root: &Path, relative: &str) -> Result<PathBuf, SessionCommandError> {
    if !crate::toolchain::is_safe_relative_path(relative) || Path::new(relative).is_absolute() {
        return Err(SessionCommandError::new(
            "user_import_policy_invalid",
            format!("An import tool path is unsafe: {relative}"),
            false,
        ));
    }
    LauncherLayout::new(root)
        .resolve_cache_relative(relative)
        .map_err(|message| SessionCommandError::new("user_import_policy_invalid", message, false))
}

fn root_relative_path(root: &Path, relative: &str) -> Result<PathBuf, SessionCommandError> {
    LauncherLayout::new(root)
        .resolve_root_relative(relative)
        .map_err(|message| SessionCommandError::new("user_import_policy_invalid", message, false))
}

fn build_import_context<'a>(
    root: &Path,
    entry: &CatalogEntry,
    policy: &'a UserInstallPolicy,
) -> Result<UserImportContext<'a>, SessionCommandError> {
    let target = resolve_user_import_target(entry, policy)?;
    build_import_context_for_target(root, &entry.stable_id, &entry.version_text, policy, &target)
}

pub(crate) fn build_import_context_for_target<'a>(
    root: &Path,
    stable_id: &str,
    version_text: &str,
    policy: &'a UserInstallPolicy,
    target: &UserImportTarget,
) -> Result<UserImportContext<'a>, SessionCommandError> {
    let toolchain = crate::toolchain::load_toolchain_policy().map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The bundled setup-tool policy is invalid: {error}"),
            false,
        )
    })?;
    let special = policy
        .special_runtime_for(stable_id, version_text)
        .map_err(|error| SessionCommandError::new("user_import_policy_invalid", error, false))?;
    let bootstrapper = if special.is_none() {
        let resolved = crate::bootstrapper_updates::resolve_cached_bootstrapper(root, &toolchain)
            .map_err(|error| {
            SessionCommandError::new(
                "user_import_bootstrapper_invalid",
                format!("The active cached Bootstrapper DLL is unavailable: {error}"),
                true,
            )
        })?;
        Some(ImportToolInput {
            source: resolved.path,
            expected_sha256: resolved.sha256,
            expected_size: Some(resolved.size_bytes),
        })
    } else {
        None
    };
    let sideloadify = if target.sideload_required {
        Some(ImportToolInput {
            source: root_relative_path(root, &toolchain.sideloadify.destination)?,
            expected_sha256: toolchain.sideloadify.sha256.to_ascii_lowercase(),
            expected_size: Some(toolchain.sideloadify.size_bytes),
        })
    } else {
        None
    };
    let seven_zip = if special.is_some_and(|runtime| runtime.archive.is_some()) {
        Some(ImportToolInput {
            source: root_relative_path(root, &toolchain.seven_zip_executable)?,
            expected_sha256: toolchain.seven_zip.executable.sha256.to_ascii_lowercase(),
            expected_size: None,
        })
    } else {
        None
    };
    let legacy_no_dll_runtime = special.is_some_and(|runtime| runtime.bootstrapper_dll.is_none());
    let hotfix = if legacy_no_dll_runtime {
        None
    } else {
        let state = crate::bootstrapper_updates::load_state(root).map_err(|error| {
            SessionCommandError::new(
                "user_import_hotfix_state_invalid",
                format!("The Bootstrapper update state is unreadable: {error}"),
                true,
            )
        })?;
        if state.hotfix.is_empty() {
            None
        } else {
            let (source, size_bytes) =
                crate::bootstrapper_updates::verified_cached_hotfix(root, &state)
                    .map_err(|error| {
                        SessionCommandError::new(
                            "user_import_hotfix_invalid",
                            format!(
                                "The active cached Hotfix.owf is unavailable or invalid: {error}"
                            ),
                            true,
                        )
                    })?
                    .ok_or_else(|| {
                        SessionCommandError::new(
                            "user_import_hotfix_invalid",
                            "The active cached Hotfix.owf is unavailable.",
                            true,
                        )
                    })?;
            Some(ImportHotfixInput {
                source,
                expected_sha256: state.hotfix_sha256.to_ascii_lowercase(),
                size_bytes,
            })
        }
    };
    Ok(UserImportContext {
        policy,
        bootstrapper,
        sideloadify,
        seven_zip,
        hotfix,
    })
}

pub(crate) fn path_for_compare(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut text = resolved.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{rest}");
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_owned();
    }
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    text.to_ascii_lowercase()
}

fn incomplete_torrent_error(relative: &Path, marker: &str) -> SessionCommandError {
    SessionCommandError::new(
        "user_import_torrent_incomplete",
        format!(
            "This downloaded folder still contains an incomplete torrent file ({marker} at {}). Wait until your torrent client finishes downloading and verifying all files, then choose the completed folder again.",
            relative.display()
        ),
        false,
    )
}

fn source_reparse_error(relative: &Path) -> SessionCommandError {
    SessionCommandError::new(
        "user_import_source_reparse",
        format!(
            "The downloaded folder contains a shortcut, junction, symlink, or other reparse point at {}. The launcher refuses links inside imported game trees.",
            relative.display()
        ),
        false,
    )
}

pub(crate) fn regular_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_dir()
            && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
    })
}

pub(crate) fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_file()
            && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
    })
}

#[derive(Debug, Clone)]
struct ValidatedUserSource {
    game_root: PathBuf,
    files: Vec<(PathBuf, u64)>,
    total_bytes: u64,
}

fn resolve_user_install_source(
    launcher_root: &Path,
    source_dir: &Path,
    expected_executable: &str,
) -> Result<ValidatedUserSource, SessionCommandError> {
    let source_text = source_dir.to_string_lossy();
    if source_text.is_empty()
        || source_text.contains('\0')
        || source_text.chars().any(char::is_control)
        || !source_dir.is_absolute()
    {
        return Err(SessionCommandError::new(
            "user_import_source_invalid",
            "Choose an absolute downloaded Warframe folder.",
            false,
        ));
    }
    let metadata = fs::symlink_metadata(source_dir).map_err(|error| {
        SessionCommandError::new(
            "user_import_source_missing",
            format!("The selected download folder could not be inspected: {error}"),
            false,
        )
    })?;
    if crate::file_ops::is_forbidden_link_reparse(source_dir, &metadata) {
        return Err(source_reparse_error(Path::new(".")));
    }
    if !metadata.file_type().is_dir() {
        return Err(SessionCommandError::new(
            "user_import_source_not_directory",
            "Choose the completed downloaded Warframe folder itself, not a file.",
            false,
        ));
    }
    let root_key = path_for_compare(launcher_root);
    let source_key = path_for_compare(source_dir);
    if source_key == root_key {
        return Err(SessionCommandError::new(
            "user_import_source_protected",
            "Choose a downloaded Warframe folder outside the OpenWF launcher root. The launcher root itself cannot be imported.",
            false,
        ));
    }
    for protected in ["Games", "Mods", "OpenWF-Core", "Launcher"] {
        let base = format!("{root_key}\\{}", protected.to_ascii_lowercase());
        if source_key == base || source_key.starts_with(&format!("{base}\\")) {
            return Err(SessionCommandError::new(
                "user_import_source_protected",
                format!(
                    "Choose the completed download outside OpenWF’s managed folders. A folder inside {protected} cannot be imported."
                ),
                false,
            ));
        }
    }

    // Inspect the entire selected tree before resolving the game root so a
    // partial marker or reparse point in a sibling wrapper is never ignored.
    let mut pending = vec![source_dir.to_path_buf()];
    let mut nonempty = false;
    let mut all_files: Vec<(PathBuf, u64)> = Vec::new();
    let mut top_level_dirs: Vec<PathBuf> = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            SessionCommandError::new(
                "user_import_source_unreadable",
                format!("Could not read the downloaded folder: {error}"),
                false,
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                SessionCommandError::new(
                    "user_import_source_unreadable",
                    format!("Could not read an entry in the downloaded folder: {error}"),
                    false,
                )
            })?;
            let path = entry.path();
            let relative = path.strip_prefix(source_dir).unwrap_or(&path).to_path_buf();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            for marker in PARTIAL_DOWNLOAD_MARKERS {
                if name.ends_with(marker) {
                    return Err(incomplete_torrent_error(&relative, marker));
                }
            }
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                SessionCommandError::new(
                    "user_import_source_unreadable",
                    format!("Could not inspect {}: {error}", relative.display()),
                    false,
                )
            })?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(source_reparse_error(&relative));
            }
            if metadata.file_type().is_dir() {
                nonempty = true;
                if relative.components().count() == 1 {
                    top_level_dirs.push(path.clone());
                }
                pending.push(path);
            } else if metadata.file_type().is_file() {
                nonempty = true;
                all_files.push((relative, metadata.len()));
            } else {
                return Err(SessionCommandError::new(
                    "user_import_source_invalid",
                    format!(
                        "The downloaded folder contains a non-regular entry at {}.",
                        relative.display()
                    ),
                    false,
                ));
            }
        }
    }
    if !nonempty {
        return Err(SessionCommandError::new(
            "user_import_executable_missing",
            format!("The selected folder is empty and does not contain {expected_executable}."),
            false,
        ));
    }

    if regular_file(&source_dir.join(expected_executable)) {
        all_files.sort_by(|left, right| left.0.cmp(&right.0));
        let total_bytes = all_files
            .iter()
            .fold(0_u64, |total, (_, size)| total.saturating_add(*size));
        return Ok(ValidatedUserSource {
            game_root: source_dir.to_path_buf(),
            files: all_files,
            total_bytes,
        });
    }
    let mut candidates: Vec<PathBuf> = top_level_dirs
        .into_iter()
        .filter(|path| regular_directory(path) && regular_file(&path.join(expected_executable)))
        .collect();
    candidates.sort();
    match candidates.len() {
        1 => {
            let game_root = candidates.remove(0);
            let wrapper = game_root
                .strip_prefix(source_dir)
                .map_err(|error| {
                    SessionCommandError::new(
                        "user_import_source_unreadable",
                        format!("Could not resolve the wrapper folder: {error}"),
                        false,
                    )
                })?
                .to_path_buf();
            let mut files = Vec::new();
            let mut total_bytes = 0_u64;
            for (relative, size) in all_files {
                if let Ok(inner) = relative.strip_prefix(&wrapper)
                    && !inner.as_os_str().is_empty()
                {
                    total_bytes = total_bytes.saturating_add(size);
                    files.push((inner.to_path_buf(), size));
                }
            }
            files.sort_by(|left, right| left.0.cmp(&right.0));
            Ok(ValidatedUserSource {
                game_root,
                files,
                total_bytes,
            })
        }
        0 => Err(SessionCommandError::new(
            "user_import_executable_missing",
            format!(
                "The completed folder does not contain {expected_executable} at its root or in a single wrapping child folder. Wait for the torrent to finish, or choose the correct build folder."
            ),
            false,
        )),
        _ => Err(SessionCommandError::new(
            "user_import_wrapper_ambiguous",
            format!(
                "More than one child folder contains {expected_executable}. Choose the specific completed build folder instead of a folder holding multiple downloads."
            ),
            false,
        )),
    }
}

fn cancelled_import() -> SessionCommandError {
    SessionCommandError::new(
        "user_import_cancelled",
        "User installation import was cancelled. The original download folder was not changed.",
        true,
    )
}

fn ensure_not_cancelled(observer: &dyn InstallObserver) -> Result<(), SessionCommandError> {
    if observer.is_cancelled() {
        Err(cancelled_import())
    } else {
        Ok(())
    }
}

fn copy_user_tree(
    game_root: &Path,
    staging: &Path,
    files: &[(PathBuf, u64)],
    total: u64,
    observer: &dyn InstallObserver,
) -> Result<(), SessionCommandError> {
    ensure_not_cancelled(observer)?;
    if files.is_empty() {
        return Err(SessionCommandError::new(
            "user_import_executable_missing",
            "The completed folder contains no regular files to import.",
            false,
        ));
    }
    fs::create_dir_all(staging).map_err(|error| {
        SessionCommandError::new(
            "user_import_staging_failed",
            format!("Could not create staging for the imported build: {error}"),
            true,
        )
    })?;
    observer.report(crate::install_service::InstallProgress {
        phase: "copying_user_install",
        message: "Copying the downloaded build into OpenWF staging".to_owned(),
        bytes_done: Some(0),
        bytes_total: Some(total),
    });
    let mut bytes_done = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut last_progress_report = Instant::now();
    for (relative, recorded_size) in files {
        ensure_not_cancelled(observer)?;
        let source = game_root.join(relative);
        let destination = staging.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                SessionCommandError::new(
                    "user_import_staging_failed",
                    format!("Could not create staging directory: {error}"),
                    true,
                )
            })?;
        }
        let mut input = File::open(&source).map_err(|error| {
            SessionCommandError::new(
                "user_import_source_unreadable",
                format!(
                    "Could not open downloaded file {}: {error}",
                    relative.display()
                ),
                false,
            )
        })?;
        let mut output = File::create(&destination).map_err(|error| {
            SessionCommandError::new(
                "user_import_staging_failed",
                format!("Could not create staged file: {error}"),
                true,
            )
        })?;
        let mut copied = 0_u64;
        loop {
            ensure_not_cancelled(observer)?;
            let count = input.read(&mut buffer).map_err(|error| {
                SessionCommandError::new(
                    "user_import_source_unreadable",
                    format!(
                        "Could not read downloaded file {}: {error}",
                        relative.display()
                    ),
                    false,
                )
            })?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count]).map_err(|error| {
                SessionCommandError::new(
                    "user_import_staging_failed",
                    format!("Could not write staged game file: {error}"),
                    true,
                )
            })?;
            copied = copied.saturating_add(count as u64);
            bytes_done = bytes_done.saturating_add(count as u64);
            if last_progress_report.elapsed() >= COPY_PROGRESS_INTERVAL {
                last_progress_report = Instant::now();
                observer.report(crate::install_service::InstallProgress {
                    phase: "copying_user_install",
                    message: "Copying the downloaded build into OpenWF staging".to_owned(),
                    bytes_done: Some(bytes_done.min(total)),
                    bytes_total: Some(total),
                });
            }
        }
        if copied != *recorded_size {
            return Err(SessionCommandError::new(
                "user_import_source_changed",
                format!(
                    "The downloaded file {} changed while it was being copied. Wait until your torrent client finishes and stop seeding changes to the folder, then try again.",
                    relative.display()
                ),
                true,
            ));
        }
        output.flush().map_err(|error| {
            SessionCommandError::new(
                "user_import_staging_failed",
                format!("Could not flush staged file: {error}"),
                true,
            )
        })?;
        drop(input);
        drop(output);
        if let Ok(metadata) = fs::symlink_metadata(&source)
            && crate::file_ops::is_forbidden_link_reparse(&source, &metadata)
        {
            return Err(source_reparse_error(relative));
        }
    }
    observer.report(crate::install_service::InstallProgress {
        phase: "copying_user_install",
        message: "Copying the downloaded build into OpenWF staging".to_owned(),
        bytes_done: Some(bytes_done.min(total)),
        bytes_total: Some(total),
    });
    ensure_not_cancelled(observer)?;
    Ok(())
}

pub(crate) fn verify_import_file(
    path: &Path,
    expected_size: Option<u64>,
    expected_sha256: &str,
    label: &str,
    retryable: bool,
) -> Result<u64, SessionCommandError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        SessionCommandError::new(
            "user_import_tool_invalid",
            format!("{label} is missing or unreadable: {error}"),
            retryable,
        )
    })?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(path, &metadata)
    {
        return Err(SessionCommandError::new(
            "user_import_tool_invalid",
            format!("{label} is not a regular file."),
            false,
        ));
    }
    let size = metadata.len();
    if let Some(expected) = expected_size
        && size != expected
    {
        return Err(SessionCommandError::new(
            "user_import_tool_invalid",
            format!("{label} size mismatch: expected {expected} bytes, found {size}."),
            false,
        ));
    }
    let actual = crate::runtime_provision::sha256_file(path)
        .map_err(|error| {
            SessionCommandError::new(
                "user_import_tool_invalid",
                format!("{label} could not be hashed: {error}"),
                false,
            )
        })?
        .to_ascii_lowercase();
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(SessionCommandError::new(
            "user_import_tool_invalid",
            format!(
                "{label} failed SHA-256 verification (expected {}, got {actual}). Finish runtime setup or run Quick Repair, then try again.",
                expected_sha256.to_ascii_lowercase()
            ),
            false,
        ));
    }
    Ok(size)
}

pub(crate) fn verify_import_tool(
    tool: &ImportToolInput,
    label: &str,
) -> Result<u64, SessionCommandError> {
    verify_import_file(
        &tool.source,
        tool.expected_size,
        &tool.expected_sha256,
        label,
        false,
    )
}

/// Extracted, verified cache for the special runtime. Missing or modified
/// cache files are errors; this function never writes.
pub(crate) fn verified_special_runtime_files(
    root: &Path,
    runtime: &SpecialRuntime,
) -> Result<Vec<(PathBuf, u64)>, String> {
    let archive = runtime.archive.as_ref().ok_or_else(|| {
        format!(
            "{} does not use a downloaded runtime archive",
            runtime.label
        )
    })?;
    let directory = LauncherLayout::new(root)
        .resolve_cache_relative(&archive.extract_directory)
        .map_err(|message| format!("extracted runtime cache path is unsafe: {message}"))?;
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("extracted runtime cache is missing: {error}"))?;
    if !metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&directory, &metadata)
    {
        return Err("extracted runtime cache is not a normal directory".to_owned());
    }
    let entries = fs::read_dir(&directory)
        .map_err(|error| format!("read extracted runtime cache: {error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read extracted runtime cache entry: {error}"))?;
    if entries.len() != runtime.files.len() {
        return Err("extracted runtime cache contains unexpected extra entries".to_owned());
    }
    let expected: HashSet<String> = runtime
        .files
        .iter()
        .map(|file| file.name.to_ascii_lowercase())
        .collect();
    for entry in &entries {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !expected.contains(&name) {
            return Err(format!(
                "unexpected cached runtime entry {}",
                entry.file_name().to_string_lossy()
            ));
        }
    }
    let mut files = Vec::with_capacity(runtime.files.len());
    for file in &runtime.files {
        let path = directory.join(&file.name);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("inspect cached {}: {error}", file.name))?;
        if !metadata.file_type().is_file()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
        {
            return Err(format!("cached {} is not a normal file", file.name));
        }
        if metadata.len() != file.size_bytes {
            return Err(format!(
                "cached {} size mismatch: expected {}, found {}",
                file.name,
                file.size_bytes,
                metadata.len()
            ));
        }
        let actual = crate::runtime_provision::sha256_file(&path)
            .map_err(|error| format!("hash cached {}: {error}", file.name))?
            .to_ascii_lowercase();
        if actual != file.sha256 {
            return Err(format!(
                "cached {} SHA-256 mismatch: expected {}, got {actual}",
                file.name, file.sha256
            ));
        }
        files.push((path, file.size_bytes));
    }
    Ok(files)
}

fn verify_extracted_special_files(
    scratch: &Path,
    runtime: &SpecialRuntime,
) -> Result<(), SessionCommandError> {
    let entries = fs::read_dir(scratch)
        .map_err(|error| {
            SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("Could not read the extracted runtime staging folder: {error}"),
                false,
            )
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("Could not inspect the extracted runtime staging folder: {error}"),
                false,
            )
        })?;
    if entries.len() != runtime.files.len() {
        return Err(SessionCommandError::new(
            "user_import_runtime_cache_failed",
            format!(
                "{} must contain exactly the {} verified runtime files.",
                runtime.label,
                runtime.files.len()
            ),
            false,
        ));
    }
    let expected: HashSet<String> = runtime
        .files
        .iter()
        .map(|file| file.name.to_ascii_lowercase())
        .collect();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !expected.contains(&name) {
            return Err(SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!(
                    "The {} archive contained unexpected member {}.",
                    runtime.label,
                    entry.file_name().to_string_lossy()
                ),
                false,
            ));
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
            SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("Could not inspect extracted runtime file: {error}"),
                false,
            )
        })?;
        if !metadata.file_type().is_file()
            || crate::file_ops::is_forbidden_link_reparse(&entry.path(), &metadata)
        {
            return Err(SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!(
                    "The {} archive produced a non-regular member.",
                    runtime.label
                ),
                false,
            ));
        }
    }
    for file in &runtime.files {
        verify_import_file(
            &scratch.join(&file.name),
            Some(file.size_bytes),
            &file.sha256,
            &format!("{} {}", runtime.label, file.name),
            false,
        )?;
    }
    Ok(())
}

pub(crate) fn ensure_special_runtime_cache(
    root: &Path,
    runtime: &SpecialRuntime,
    context: &UserImportContext<'_>,
    work_directory: &Path,
    observer: &dyn InstallObserver,
) -> Result<Vec<(PathBuf, u64)>, SessionCommandError> {
    let archive = runtime.archive.as_ref().ok_or_else(|| {
        SessionCommandError::new(
            "user_import_runtime_cache_failed",
            format!(
                "{} does not use a downloaded runtime archive.",
                runtime.label
            ),
            false,
        )
    })?;
    if let Ok(files) = verified_special_runtime_files(root, runtime) {
        return Ok(files);
    }
    let archive_path = cache_relative_path(root, &archive.cache_file)?;
    verify_import_file(
        &archive_path,
        Some(archive.size_bytes),
        &archive.sha256,
        &format!("{} archive", runtime.label),
        true,
    )?;
    let seven_zip = context.seven_zip.as_ref().ok_or_else(|| {
        SessionCommandError::new(
            "user_import_tool_invalid",
            "The launcher has no verified 7-Zip executable configured to unpack the runtime.",
            false,
        )
    })?;
    verify_import_tool(seven_zip, "7-Zip executable")?;
    ensure_not_cancelled(observer)?;
    let scratch = work_directory.join("runtime-extract");
    if scratch.exists() {
        return Err(SessionCommandError::new(
            "user_import_staging_failed",
            "The runtime extraction scratch directory already exists.",
            true,
        ));
    }
    crate::legacy_fixes::extract_overlay_archive(&seven_zip.source, &archive_path, &scratch, None)
        .map_err(|message| {
            SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("{} could not be unpacked safely: {message}", runtime.label),
                true,
            )
        })?;
    ensure_not_cancelled(observer)?;
    verify_extracted_special_files(&scratch, runtime)?;
    let canonical = LauncherLayout::new(root)
        .resolve_cache_relative(&archive.extract_directory)
        .map_err(|message| {
            SessionCommandError::new("user_import_runtime_cache_failed", message, false)
        })?;
    fs::create_dir_all(&canonical).map_err(|error| {
        SessionCommandError::new(
            "user_import_runtime_cache_failed",
            format!("Could not create the runtime cache folder: {error}"),
            true,
        )
    })?;
    for file in &runtime.files {
        let size = crate::bootstrapper_updates::deploy_verified_file(
            &scratch.join(&file.name),
            &canonical.join(&file.name),
            &file.sha256,
        )
        .map_err(|error| {
            SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("Could not cache {}: {error}", file.name),
                true,
            )
        })?;
        if size != file.size_bytes {
            return Err(SessionCommandError::new(
                "user_import_runtime_cache_failed",
                format!("Cached {} changed size while activating it.", file.name),
                true,
            ));
        }
    }
    ensure_not_cancelled(observer)?;
    verified_special_runtime_files(root, runtime).map_err(|message| {
        SessionCommandError::new(
            "user_import_runtime_cache_failed",
            format!(
                "The extracted {} failed verification: {message}",
                runtime.label
            ),
            true,
        )
    })
}

pub(crate) trait SideloadRunner {
    fn transform(&self, executable: &Path, target: &Path) -> Result<(), String>;
}

pub(crate) struct CommandSideloadRunner;

impl SideloadRunner for CommandSideloadRunner {
    fn transform(&self, executable: &Path, target: &Path) -> Result<(), String> {
        let output = Command::new(executable)
            .arg(target)
            .current_dir(target.parent().unwrap_or_else(|| Path::new(".")))
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|error| format!("could not start Sideloadify: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "Sideloadify exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInstallImportReceipt {
    pub operation_id: String,
    pub catalog_id: String,
    pub target_version: String,
    pub instance_directory: PathBuf,
    pub executable_name: String,
    pub bootstrapper_dll: Option<String>,
    pub install_kind: &'static str,
    pub installed_files: usize,
    pub installed_bytes: u64,
    pub manifest_sha256: String,
}

pub(crate) fn cleanup_work_directory(root: &Path, work_directory: &Path) {
    let _ = fs::remove_dir_all(work_directory);
    let _ = LauncherLayout::new(root).cleanup_empty_work();
}

pub(crate) fn ensure_user_import_disk_space(
    root: &Path,
    source_bytes: u64,
) -> Result<(), SessionCommandError> {
    let required =
        source_bytes.saturating_add(crate::install_service::INSTALL_SAFETY_HEADROOM_BYTES);
    let available = crate::disk_space::available_bytes(root).map_err(|error| {
        SessionCommandError::new(
            "user_import_disk_space_check_failed",
            format!(
                "Could not check free disk space for the imported build at {}: {error}",
                root.display()
            ),
            true,
        )
    })?;
    if available >= required {
        return Ok(());
    }
    Err(SessionCommandError {
        code: "insufficient_disk_space".to_owned(),
        message: format!(
            "Not enough free disk space in {}: about {} is required to copy and stage the downloaded build plus {} safety headroom, but only {} is available on that drive. Free space or change the launcher folder, then try again. The downloaded folder was not changed.",
            root.display(),
            crate::disk_space::format_gb(required),
            crate::disk_space::format_gb(crate::install_service::INSTALL_SAFETY_HEADROOM_BYTES),
            crate::disk_space::format_gb(available),
        ),
        detail: Some(format!(
            "required={}; available={}; root={}",
            crate::disk_space::format_gb(required),
            crate::disk_space::format_gb(available),
            root.display()
        )),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

fn validate_operation_id(operation_id: &str) -> Result<(), SessionCommandError> {
    if operation_id.is_empty()
        || operation_id.len() > 128
        || operation_id.starts_with('.')
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return Err(SessionCommandError::new(
            "user_import_operation_id_invalid",
            "The import operation identifier is not a safe work folder name.",
            false,
        ));
    }
    Ok(())
}

/// Blocking import implementation used by the Tauri job and unit tests.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_user_install_import(
    root: &Path,
    entry: &CatalogEntry,
    source_dir: &Path,
    operation_id: &str,
    context: &UserImportContext<'_>,
    observer: &dyn InstallObserver,
    sideload_runner: &dyn SideloadRunner,
) -> Result<UserInstallImportReceipt, SessionCommandError> {
    validate_operation_id(operation_id)?;
    let target = resolve_user_import_target(entry, context.policy)?;
    let special = context
        .policy
        .special_runtime_for(&entry.stable_id, &entry.version_text)
        .map_err(|error| SessionCommandError::new("user_import_policy_invalid", error, false))?;
    if special.is_none() {
        if target.bootstrapper_dll.is_none() {
            return Err(SessionCommandError::new(
                "user_import_bootstrapper_missing",
                "This build needs a Bootstrapper DLL, but none is configured.",
                false,
            ));
        }
        let bootstrapper = context.bootstrapper.as_ref().ok_or_else(|| {
            SessionCommandError::new(
                "user_import_tool_invalid",
                "The cached Bootstrapper DLL input is missing for this import.",
                false,
            )
        })?;
        verify_import_tool(bootstrapper, "Bootstrapper DLL")?;
    }
    if target.sideload_required {
        let sideloadify = context.sideloadify.as_ref().ok_or_else(|| {
            SessionCommandError::new(
                "user_import_tool_invalid",
                "This build requires Sideloadify, but its verified executable input is missing.",
                false,
            )
        })?;
        verify_import_tool(sideloadify, "Sideloadify")?;
    }
    if let Some(hotfix) = &context.hotfix {
        verify_import_file(
            &hotfix.source,
            Some(hotfix.size_bytes),
            &hotfix.expected_sha256,
            "active cached Hotfix.owf",
            false,
        )?;
    }
    ensure_not_cancelled(observer)?;
    let layout = LauncherLayout::new(root);
    let instance_id =
        crate::layout::choose_build_folder_name(root, &entry.stable_id, &entry.version_text)
            .map_err(|error| match error {
                crate::layout::BuildFolderNameError::AlreadyInstalled { .. } => {
                    SessionCommandError::new(
                        "build_already_installed",
                        "That build is already present in this launcher folder.",
                        false,
                    )
                }
                other => SessionCommandError::new("invalid_instance_id", other.to_string(), false),
            })?;
    let final_directory = layout.game_dir(&instance_id);
    if final_directory.exists() {
        return Err(SessionCommandError::new(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ));
    }
    let work_directory = layout.work_install_dir(operation_id);
    if work_directory.exists() {
        return Err(SessionCommandError::new(
            "user_import_work_exists",
            "An import scratch folder with this operation ID already exists.",
            true,
        ));
    }
    let validated_source = resolve_user_install_source(root, source_dir, &target.executable_name)?;
    ensure_not_cancelled(observer)?;
    ensure_user_import_disk_space(root, validated_source.total_bytes)?;
    ensure_not_cancelled(observer)?;
    fs::create_dir_all(&work_directory).map_err(|error| {
        SessionCommandError::new(
            "user_import_staging_failed",
            format!("Could not create the import work folder: {error}"),
            true,
        )
    })?;

    let result = (|| -> Result<UserInstallImportReceipt, SessionCommandError> {
        let staging = work_directory.join("staging");
        copy_user_tree(
            &validated_source.game_root,
            &staging,
            &validated_source.files,
            validated_source.total_bytes,
            observer,
        )?;
        ensure_not_cancelled(observer)?;

        if target.sideload_required {
            observer.report(crate::install_service::InstallProgress {
                phase: "sideloadifying",
                message: "Applying the official Sideloadify import transform".to_owned(),
                bytes_done: None,
                bytes_total: None,
            });
            let sideloadify = context.sideloadify.as_ref().ok_or_else(|| {
                SessionCommandError::new(
                    "user_import_tool_invalid",
                    "Sideloadify is unavailable for this build.",
                    false,
                )
            })?;
            let staged_executable = staging.join(&target.executable_name);
            if !regular_file(&staged_executable) {
                return Err(SessionCommandError::new(
                    "user_import_source_invalid",
                    format!(
                        "Staged {} is missing or is not a regular file.",
                        target.executable_name
                    ),
                    false,
                ));
            }
            sideload_runner
                .transform(&sideloadify.source, &staged_executable)
                .map_err(|message| {
                    SessionCommandError::new(
                        "user_import_sideloadify_failed",
                        format!(
                            "Sideloadify could not prepare {} for this build: {message}",
                            target.executable_name
                        ),
                        true,
                    )
                })?;
            ensure_not_cancelled(observer)?;
            if !regular_file(&staged_executable) {
                return Err(SessionCommandError::new(
                    "user_import_sideloadify_failed",
                    "Sideloadify did not leave a regular game executable in staging.",
                    false,
                ));
            }
        }

        if let Some(runtime) = special {
            if !runtime.files.is_empty() {
                observer.report(crate::install_service::InstallProgress {
                    phase: "installing_runtime",
                    message: format!("Deploying the verified {}", runtime.label),
                    bytes_done: None,
                    bytes_total: None,
                });
                let cached_files = ensure_special_runtime_cache(
                    root,
                    runtime,
                    context,
                    &work_directory,
                    observer,
                )?;
                for (cached, _) in cached_files {
                    let name = cached
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or_else(|| {
                            SessionCommandError::new(
                                "user_import_runtime_cache_failed",
                                "The cached runtime file name is invalid.",
                                false,
                            )
                        })?;
                    let expected = runtime
                        .files
                        .iter()
                        .find(|file| file.name.eq_ignore_ascii_case(name))
                        .ok_or_else(|| {
                            SessionCommandError::new(
                                "user_import_runtime_cache_failed",
                                "The cached runtime file is not declared in the registry.",
                                false,
                            )
                        })?;
                    crate::bootstrapper_updates::deploy_verified_file(
                        &cached,
                        &staging.join(&expected.name),
                        &expected.sha256,
                    )
                    .map_err(|error| {
                        SessionCommandError::new(
                            "user_import_runtime_deploy_failed",
                            format!("Could not deploy {}: {error}", expected.name),
                            true,
                        )
                    })?;
                }
            }
        } else {
            let bootstrapper = context.bootstrapper.as_ref().ok_or_else(|| {
                SessionCommandError::new(
                    "user_import_tool_invalid",
                    "The cached Bootstrapper DLL input is missing for this import.",
                    false,
                )
            })?;
            let dll = target.bootstrapper_dll.as_deref().ok_or_else(|| {
                SessionCommandError::new(
                    "user_import_bootstrapper_missing",
                    "This build has no target Bootstrapper filename.",
                    false,
                )
            })?;
            observer.report(crate::install_service::InstallProgress {
                phase: "installing_bootstrapper",
                message: format!("Installing the verified Bootstrapper as {dll}"),
                bytes_done: None,
                bytes_total: None,
            });
            crate::bootstrapper_updates::deploy_verified_file(
                &bootstrapper.source,
                &staging.join(dll),
                &bootstrapper.expected_sha256,
            )
            .map_err(|error| {
                SessionCommandError::new(
                    "user_import_bootstrapper_failed",
                    format!("Could not deploy the Bootstrapper DLL: {error}"),
                    true,
                )
            })?;
        }

        if let Some(hotfix) = &context.hotfix {
            ensure_not_cancelled(observer)?;
            let openwf = staging.join("OpenWF");
            fs::create_dir_all(&openwf).map_err(|error| {
                SessionCommandError::new(
                    "user_import_staging_failed",
                    format!("Could not create the staged OpenWF folder: {error}"),
                    true,
                )
            })?;
            crate::bootstrapper_updates::deploy_verified_file(
                &hotfix.source,
                &openwf.join("Hotfix.owf"),
                &hotfix.expected_sha256,
            )
            .map_err(|error| {
                SessionCommandError::new(
                    "user_import_hotfix_failed",
                    format!("Could not deploy the active cached Hotfix.owf: {error}"),
                    true,
                )
            })?;
        }
        ensure_not_cancelled(observer)?;

        let metadata = crate::installed_manifest::ManifestWriteMetadata {
            executable_name: &target.executable_name,
            supported_languages: &entry.languages,
            supported_graphics_drivers: &entry.graphics_drivers,
            install_kind: INSTALL_KIND_USER_IMPORT,
            sideload_required: None,
        };
        let manifest = crate::installed_manifest::write_staged_manifest_with_metadata(
            &staging,
            &entry.stable_id,
            &entry.version_text,
            target.bootstrapper_dll.as_deref(),
            operation_id,
            "",
            &[],
            &metadata,
            Some(observer),
        )
        .map_err(|message| {
            SessionCommandError::new(
                "user_import_manifest_failed",
                format!("Could not write the imported build integrity record: {message}"),
                false,
            )
        })?;
        let installed_files = manifest.files.len();
        let installed_bytes = manifest.files.iter().map(|file| file.size).sum();
        if crate::installed_manifest::verify_installed(&staging, false).status != "ok" {
            return Err(SessionCommandError::new(
                "user_import_verification_failed",
                "The staged import did not pass integrity verification and was not committed.",
                true,
            ));
        }
        ensure_not_cancelled(observer)?;
        if final_directory.exists() {
            return Err(SessionCommandError::new(
                "user_import_destination_exists",
                "An installed folder for this build appeared during import; nothing was overwritten.",
                false,
            ));
        }
        let games = layout.games_dir();
        fs::create_dir_all(&games).map_err(|error| {
            SessionCommandError::new(
                "user_import_commit_failed",
                format!("Could not create the Games folder: {error}"),
                true,
            )
        })?;
        fs::rename(&staging, &final_directory).map_err(|error| {
            SessionCommandError::new(
                "user_import_commit_failed",
                format!("Could not commit the verified imported build: {error}"),
                true,
            )
        })?;
        observer.report(crate::install_service::InstallProgress {
            phase: "committing",
            message: "Committed the verified imported build".to_owned(),
            bytes_done: None,
            bytes_total: None,
        });
        let manifest_sha256 =
            crate::runtime_provision::sha256_file(&final_directory.join(INSTALLED_MANIFEST_FILE))
                .map_err(|error| {
                SessionCommandError::new(
                    "user_import_commit_failed",
                    format!(
                        "Imported build committed, but its manifest could not be hashed: {error}"
                    ),
                    true,
                )
            })?;
        Ok(UserInstallImportReceipt {
            operation_id: operation_id.to_owned(),
            catalog_id: entry.stable_id.clone(),
            target_version: entry.version_text.clone(),
            instance_directory: final_directory.clone(),
            executable_name: target.executable_name.clone(),
            bootstrapper_dll: target.bootstrapper_dll.clone(),
            install_kind: INSTALL_KIND_USER_IMPORT,
            installed_files,
            installed_bytes,
            manifest_sha256,
        })
    })();
    cleanup_work_directory(root, &work_directory);
    result
}

fn special_archive_download(
    root: &Path,
    runtime: &SpecialRuntime,
) -> Result<PathBuf, SessionCommandError> {
    let archive = runtime.archive.as_ref().ok_or_else(|| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!(
                "{} does not use a downloaded runtime archive.",
                runtime.label
            ),
            false,
        )
    })?;
    cache_relative_path(root, &archive.cache_file)
}

pub(crate) async fn download_special_runtime(
    root: &Path,
    runtime: &SpecialRuntime,
    handle: &JobHandle,
) -> Result<(), SessionCommandError> {
    let archive = runtime.archive.as_ref().ok_or_else(|| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!(
                "{} does not use a downloaded runtime archive.",
                runtime.label
            ),
            false,
        )
    })?;
    let destination = special_archive_download(root, runtime)?;
    let cancel = handle.cancel_flag();
    handle.update(
        "acquiring_runtime",
        format!("Downloading the pinned {}", runtime.label),
        None,
        Some(archive.size_bytes),
    );
    let label = runtime.label.clone();
    download(
        &DownloadRequest {
            url: archive.url.clone(),
            destination,
            expected_size: Some(archive.size_bytes),
            expected_sha256: Some(archive.sha256.clone()),
        },
        Some(&cancel),
        |progress| {
            handle.update(
                "acquiring_runtime",
                format!("Downloading the pinned {label}"),
                Some(progress.bytes_done),
                progress.bytes_total.or(Some(archive.size_bytes)),
            );
        },
    )
    .await
    .map(|_| ())
    .map_err(|error: DownloadError| {
        if error.is_cancelled() || handle.is_cancelled() {
            cancelled_import()
        } else {
            SessionCommandError::new(
                "user_import_runtime_download_failed",
                format!(
                    "Could not acquire the pinned {} archive: {error}",
                    runtime.label
                ),
                error.retryable,
            )
        }
    })
}

struct UserImportJobObserver(Arc<JobHandle>);

impl InstallObserver for UserImportJobObserver {
    fn report(&self, progress: crate::install_service::InstallProgress) {
        self.0.update(
            progress.phase,
            progress.message,
            progress.bytes_done,
            progress.bytes_total,
        );
    }

    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

async fn run_user_import_job(
    root: PathBuf,
    entry: CatalogEntry,
    source_dir: PathBuf,
    operation_id: String,
    handle: Arc<JobHandle>,
) -> Result<UserInstallImportReceipt, SessionCommandError> {
    handle.update(
        "starting",
        "Checking the completed folder and cached setup tools",
        None,
        None,
    );
    let user_policy = policy().map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    if let Some(runtime) = user_policy
        .special_runtime_for(&entry.stable_id, &entry.version_text)
        .map_err(|error| SessionCommandError::new("user_import_policy_invalid", error, false))?
        && runtime.archive.is_some()
    {
        download_special_runtime(&root, runtime, &handle).await?;
    }
    if handle.is_cancelled() {
        return Err(cancelled_import());
    }
    let worker_handle = handle.clone();
    tokio::task::spawn_blocking(move || {
        let policy = policy().map_err(|error| {
            SessionCommandError::new(
                "user_import_policy_invalid",
                format!("The user-installation policy is invalid: {error}"),
                false,
            )
        })?;
        let context = build_import_context(&root, &entry, policy)?;
        let observer = UserImportJobObserver(worker_handle);
        let receipt = execute_user_install_import(
            &root,
            &entry,
            &source_dir,
            &operation_id,
            &context,
            &observer,
            &CommandSideloadRunner,
        )?;
        Ok(receipt)
    })
    .await
    .map_err(|error| {
        SessionCommandError::new(
            "user_import_worker_failed",
            format!("The downloaded-folder import worker stopped unexpectedly: {error}"),
            true,
        )
    })?
}

/// Start an observable, cancellable import of one completed downloaded
/// Warframe tree. The source folder is read only; progress is handed to Play
/// through the returned JobView.
#[tauri::command]
pub async fn start_user_install_import(
    catalog_id: String,
    source_dir: String,
    catalog: State<'_, Arc<CatalogService>>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<JobView, SessionCommandError> {
    ensure_configured(paths.as_ref(), "importing a downloaded build")?;
    let view = catalog.current_view();
    let entry = view
        .entries
        .into_iter()
        .find(|entry| entry.stable_id == catalog_id)
        .ok_or_else(|| {
            SessionCommandError::new(
                "catalog_row_not_found",
                "That build is not present in the current local catalog.",
                false,
            )
        })?;
    validate_importable_entry(&entry)?;
    let root = paths.root();
    let policy = policy().map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    let target = resolve_user_import_target(&entry, policy)?;
    let source_path = PathBuf::from(&source_dir);
    let instance_id =
        crate::layout::choose_build_folder_name(&root, &entry.stable_id, &entry.version_text)
            .map_err(|error| match error {
                crate::layout::BuildFolderNameError::AlreadyInstalled { .. } => {
                    SessionCommandError::new(
                        "build_already_installed",
                        "That build is already present in this launcher folder.",
                        false,
                    )
                }
                other => SessionCommandError::new("invalid_instance_id", other.to_string(), false),
            })?;
    if LauncherLayout::new(&root).game_dir(&instance_id).exists() {
        return Err(SessionCommandError::new(
            "build_already_installed",
            "That build is already present in this launcher folder.",
            false,
        ));
    }
    let Some(job) = jobs.try_create_exclusive(
        "userImport",
        &entry.version_text,
        Some(&entry.stable_id),
        false,
    ) else {
        return Err(SessionCommandError::new(
            "jobs_busy",
            "Another preparation or installation is already running.",
            false,
        ));
    };
    job.configure_user_import_messages();
    sessions.reap_exited_game().await;
    if sessions.is_occupied().await {
        jobs.rollback_create(&job);
        return Err(SessionCommandError::new(
            "user_import_session_active",
            "Stop the current OpenWF session before importing a downloaded build.",
            false,
        ));
    }
    let runtime_check_root = root.clone();
    let runtime_ready = match tokio::task::spawn_blocking(move || {
        crate::runtime_manifest::verify_runtime(&runtime_check_root).is_ok()
    })
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(SessionCommandError::new(
                "runtime_check_failed",
                format!("Checking the local runtime stopped unexpectedly: {error}"),
                true,
            ));
        }
    };
    if !runtime_ready {
        jobs.rollback_create(&job);
        return Err(SessionCommandError::new(
            "runtime_not_ready",
            "Finish setting up OpenWF in Settings before importing a downloaded build.",
            false,
        ));
    }
    let validation_root = root.clone();
    let validation_source = source_path.clone();
    let expected_executable = target.executable_name.clone();
    let validated = tokio::task::spawn_blocking(move || {
        resolve_user_install_source(&validation_root, &validation_source, &expected_executable)
            .map(|_| ())
    })
    .await;
    match validated {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            jobs.rollback_create(&job);
            return Err(error);
        }
        Err(error) => {
            jobs.rollback_create(&job);
            return Err(SessionCommandError::new(
                "user_import_validation_failed",
                format!("Validating the downloaded folder stopped unexpectedly: {error}"),
                true,
            ));
        }
    }
    let operation_id = job.view().id;
    let worker = job.clone();
    tauri::async_runtime::spawn(async move {
        let outcome =
            run_user_import_job(root, entry, source_path, operation_id, worker.clone()).await;
        match outcome {
            Ok(receipt) => {
                let result = serde_json::to_value(receipt).unwrap_or(serde_json::Value::Null);
                worker.succeed(result, "Verified downloaded build imported");
            }
            Err(error) if worker.is_cancelled() || error.code == "user_import_cancelled" => {
                worker.finish_interrupted();
            }
            Err(error) => worker.fail(JobError {
                code: error.code,
                message: error.message,
                detail: error.detail,
                retryable: error.retryable,
            }),
        }
    });
    Ok(job.view())
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OptionalBuildPatchReceipt {
    pub instance_id: String,
    pub patch_id: String,
    pub label: String,
    pub sha256: String,
    pub already_applied: bool,
    pub updated_files: Vec<String>,
}

fn optional_patch_error(
    code: &'static str,
    message: impl Into<String>,
    retryable: bool,
) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn ensure_optional_patch_allowed(
    jobs_active: bool,
    session_active: bool,
) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(optional_patch_error(
            "optional_patch_jobs_active",
            "Wait for the active job to finish before installing the English patch.",
            true,
        ));
    }
    if session_active {
        return Err(optional_patch_error(
            "optional_patch_session_active",
            "Stop the OpenWF session before installing the English patch.",
            false,
        ));
    }
    Ok(())
}

struct OptionalPatchContext {
    instance_directory: PathBuf,
    patch: OptionalEnglishPatch,
    already_applied: bool,
}

impl OptionalPatchContext {
    fn receipt(
        &self,
        instance_id: &str,
        already_applied: bool,
        updated_files: Vec<String>,
    ) -> OptionalBuildPatchReceipt {
        OptionalBuildPatchReceipt {
            instance_id: instance_id.to_owned(),
            patch_id: self.patch.id.clone(),
            label: self.patch.label.clone(),
            sha256: self.patch.sha256.clone(),
            already_applied,
            updated_files,
        }
    }
}

fn resolve_optional_patch_context(
    root: &Path,
    instance_id: &str,
    user_policy: &UserInstallPolicy,
) -> Result<OptionalPatchContext, SessionCommandError> {
    validate_instance_id(instance_id).map_err(|error| {
        optional_patch_error("optional_patch_invalid_instance", error.message, false)
    })?;
    let games = LauncherLayout::new(root).games_dir();
    let games_meta = fs::symlink_metadata(&games).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            optional_patch_error(
                "optional_patch_instance_not_found",
                "That installed build was not found in this launcher folder.",
                false,
            )
        } else {
            optional_patch_error(
                "optional_patch_unsafe_path",
                format!("Could not inspect the installed builds folder: {error}"),
                true,
            )
        }
    })?;
    if !games_meta.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&games, &games_meta)
    {
        return Err(optional_patch_error(
            "optional_patch_unsafe_path",
            "The installed builds folder is not a normal directory.",
            false,
        ));
    }
    let instance = games.join(instance_id);
    let instance_meta = fs::symlink_metadata(&instance).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            optional_patch_error(
                "optional_patch_instance_not_found",
                "That installed build was not found in this launcher folder.",
                false,
            )
        } else {
            optional_patch_error(
                "optional_patch_unsafe_path",
                format!("Could not inspect the installed build: {error}"),
                true,
            )
        }
    })?;
    if !instance_meta.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&instance, &instance_meta)
        || instance.parent() != Some(games.as_path())
    {
        return Err(optional_patch_error(
            "optional_patch_unsafe_path",
            "The installed build is not a normal direct folder under Games.",
            false,
        ));
    }
    let manifest_path = instance.join(INSTALLED_MANIFEST_FILE);
    let manifest_meta = fs::symlink_metadata(&manifest_path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            optional_patch_error(
                "optional_patch_manifest_invalid",
                "The installed build has no readable integrity record.",
                false,
            )
        } else {
            optional_patch_error(
                "optional_patch_unsafe_path",
                format!("Could not inspect the installed integrity record: {error}"),
                true,
            )
        }
    })?;
    if !manifest_meta.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(&manifest_path, &manifest_meta)
    {
        return Err(optional_patch_error(
            "optional_patch_unsafe_path",
            "The installed integrity record is not a normal file.",
            false,
        ));
    }
    let manifest = load_manifest(&instance).map_err(|error| {
        optional_patch_error(
            "optional_patch_manifest_invalid",
            format!("The installed integrity record is invalid: {error}"),
            false,
        )
    })?;
    let patch = user_policy
        .optional_english_patch_for(&manifest.catalog_id, &manifest.target_version)
        .map_err(|error| {
            optional_patch_error(
                "optional_patch_policy_invalid",
                format!("The optional English patch policy is invalid: {error}"),
                false,
            )
        })?
        .cloned()
        .ok_or_else(|| {
            optional_patch_error(
                "optional_patch_not_available",
                "This installed build has no pinned optional patch.",
                false,
            )
        })?;
    let already_applied = manifest.has_applied_optional_patch(&patch.id, &patch.sha256);
    Ok(OptionalPatchContext {
        instance_directory: instance,
        patch,
        already_applied,
    })
}

fn ensure_normal_patch_directory(path: &Path, label: &str) -> Result<(), SessionCommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
            {
                Ok(())
            } else {
                Err(optional_patch_error(
                    "optional_patch_unsafe_path",
                    format!("{label} is not a normal directory."),
                    false,
                ))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|create_error| {
                optional_patch_error(
                    "optional_patch_unsafe_path",
                    format!("Could not create {label}: {create_error}"),
                    true,
                )
            })?;
            let metadata = fs::symlink_metadata(path).map_err(|inspect_error| {
                optional_patch_error(
                    "optional_patch_unsafe_path",
                    format!("Could not inspect {label}: {inspect_error}"),
                    true,
                )
            })?;
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
            {
                Ok(())
            } else {
                Err(optional_patch_error(
                    "optional_patch_unsafe_path",
                    format!("{label} is not a normal directory."),
                    false,
                ))
            }
        }
        Err(error) => Err(optional_patch_error(
            "optional_patch_unsafe_path",
            format!("Could not inspect {label}: {error}"),
            true,
        )),
    }
}

fn prepare_optional_patch_download(
    root: &Path,
    cache_file: &str,
) -> Result<PathBuf, SessionCommandError> {
    let layout = LauncherLayout::new(root);
    ensure_normal_patch_directory(&layout.cache_dir(), "The launcher cache folder")?;
    ensure_normal_patch_directory(&layout.fixes_cache_dir(), "The patch cache folder")?;
    let destination = cache_relative_path(root, cache_file).map_err(|error| {
        optional_patch_error("optional_patch_policy_invalid", error.message, false)
    })?;
    match fs::symlink_metadata(&destination) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(&destination, &metadata) => {}
        Ok(_) => {
            return Err(optional_patch_error(
                "optional_patch_unsafe_path",
                "The cached English patch path is not a normal file.",
                false,
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(optional_patch_error(
                "optional_patch_unsafe_path",
                format!("Could not inspect the cached English patch path: {error}"),
                true,
            ));
        }
    }
    Ok(destination)
}

fn verify_optional_patch_archive(
    archive: &Path,
    patch: &OptionalEnglishPatch,
) -> Result<(), SessionCommandError> {
    let metadata = fs::symlink_metadata(archive).map_err(|error| {
        optional_patch_error(
            "optional_patch_archive_invalid",
            format!("The {} archive is unavailable: {error}", patch.label),
            true,
        )
    })?;
    if !metadata.file_type().is_file()
        || crate::file_ops::is_forbidden_link_reparse(archive, &metadata)
    {
        return Err(optional_patch_error(
            "optional_patch_unsafe_path",
            "The optional patch archive is not a normal file.",
            false,
        ));
    }
    if metadata.len() != patch.size_bytes {
        return Err(optional_patch_error(
            "optional_patch_archive_invalid",
            format!(
                "The {} archive size mismatch: expected {} bytes, found {}.",
                patch.label,
                patch.size_bytes,
                metadata.len()
            ),
            false,
        ));
    }
    let actual = crate::runtime_provision::sha256_file(archive).map_err(|error| {
        optional_patch_error(
            "optional_patch_archive_invalid",
            format!("Could not hash the {} archive: {error}", patch.label),
            true,
        )
    })?;
    if !actual.eq_ignore_ascii_case(&patch.sha256) {
        return Err(optional_patch_error(
            "optional_patch_archive_invalid",
            format!("The {} archive failed SHA-256 verification.", patch.label),
            false,
        ));
    }
    Ok(())
}

fn validate_optional_patch_members(
    members: &[String],
    patch: &OptionalEnglishPatch,
) -> Result<(), SessionCommandError> {
    let mut expected: Vec<&str> = patch
        .layout
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let mut actual: Vec<&str> = members.iter().map(String::as_str).collect();
    expected.sort_unstable();
    actual.sort_unstable();
    if expected != actual {
        return Err(optional_patch_error(
            "optional_patch_layout_invalid",
            "The optional patch archive does not match its verified root-level file layout.",
            false,
        ));
    }
    Ok(())
}

fn patch_relative_path(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    path
}

fn validate_extracted_optional_patch(
    scratch: &Path,
    patch: &OptionalEnglishPatch,
) -> Result<(), SessionCommandError> {
    let root_meta = fs::symlink_metadata(scratch).map_err(|error| {
        optional_patch_error(
            "optional_patch_apply_failed",
            format!("The extracted optional patch folder is missing: {error}"),
            true,
        )
    })?;
    if !root_meta.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(scratch, &root_meta)
    {
        return Err(optional_patch_error(
            "optional_patch_unsafe_path",
            "The extracted optional patch folder is not a normal directory.",
            false,
        ));
    }
    let mut pending = vec![scratch.to_path_buf()];
    let mut found = HashSet::new();
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|error| {
                optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not inspect optional patch scratch: {error}"),
                    true,
                )
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not inspect optional patch scratch entry: {error}"),
                    true,
                )
            })?;
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not inspect extracted optional patch entry: {error}"),
                    true,
                )
            })?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(optional_patch_error(
                    "optional_patch_unsafe_path",
                    "The optional patch extraction produced a link or reparse point.",
                    false,
                ));
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                let relative = path.strip_prefix(scratch).map_err(|error| {
                    optional_patch_error(
                        "optional_patch_layout_invalid",
                        format!("Could not resolve an extracted optional patch member: {error}"),
                        false,
                    )
                })?;
                let key = relative
                    .components()
                    .map(|component| match component {
                        std::path::Component::Normal(part) => {
                            part.to_str().map(str::to_owned).ok_or_else(|| {
                                optional_patch_error(
                                    "optional_patch_layout_invalid",
                                    "An extracted optional patch member name is not valid UTF-8.",
                                    false,
                                )
                            })
                        }
                        _ => Err(optional_patch_error(
                            "optional_patch_layout_invalid",
                            "An extracted optional patch member escaped its scratch root.",
                            false,
                        )),
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .join("/");
                if !found.insert(key) {
                    return Err(optional_patch_error(
                        "optional_patch_layout_invalid",
                        "The optional patch extraction produced duplicate members.",
                        false,
                    ));
                }
            } else {
                return Err(optional_patch_error(
                    "optional_patch_unsafe_path",
                    "The optional patch extraction produced a non-regular member.",
                    false,
                ));
            }
        }
    }
    let expected: HashSet<&str> = patch
        .layout
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    if found.len() != expected.len() || expected.iter().any(|path| !found.contains(*path)) {
        return Err(optional_patch_error(
            "optional_patch_layout_invalid",
            "The extracted optional patch does not match its verified file layout.",
            false,
        ));
    }
    for expected_file in &patch.layout.files {
        let path = patch_relative_path(scratch, &expected_file.path);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            optional_patch_error(
                "optional_patch_layout_invalid",
                format!(
                    "The extracted optional patch file {} is unavailable: {error}",
                    expected_file.path
                ),
                true,
            )
        })?;
        if !metadata.file_type().is_file()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
            || metadata.len() != expected_file.size_bytes
        {
            return Err(optional_patch_error(
                "optional_patch_layout_invalid",
                format!(
                    "The extracted optional patch file {} does not match its verified size and type.",
                    expected_file.path
                ),
                false,
            ));
        }
        let actual = crate::runtime_provision::sha256_file(&path).map_err(|error| {
            optional_patch_error(
                "optional_patch_apply_failed",
                format!("Could not hash {}: {error}", expected_file.path),
                true,
            )
        })?;
        if !actual.eq_ignore_ascii_case(&expected_file.sha256) {
            return Err(optional_patch_error(
                "optional_patch_layout_invalid",
                format!(
                    "The extracted optional patch file {} failed SHA-256 verification.",
                    expected_file.path
                ),
                false,
            ));
        }
    }
    Ok(())
}

fn resolve_optional_patch_destination(
    instance: &Path,
    destination: &str,
) -> Result<PathBuf, SessionCommandError> {
    match destination {
        "gameRoot" => Ok(instance.to_path_buf()),
        "Cache.Windows" => {
            let entries = fs::read_dir(instance).map_err(|error| {
                optional_patch_error(
                    "optional_patch_unsafe_path",
                    format!("Could not inspect the installed build folder: {error}"),
                    true,
                )
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    optional_patch_error(
                        "optional_patch_unsafe_path",
                        format!("Could not inspect an installed build entry: {error}"),
                        true,
                    )
                })?;
                if entry
                    .file_name()
                    .to_str()
                    .is_none_or(|name| !name.eq_ignore_ascii_case("Cache.Windows"))
                {
                    continue;
                }
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path).map_err(|error| {
                    optional_patch_error(
                        "optional_patch_unsafe_path",
                        format!("Could not inspect Cache.Windows: {error}"),
                        true,
                    )
                })?;
                if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                    return Err(optional_patch_error(
                        "optional_patch_unsafe_path",
                        "Cache.Windows is a link or reparse point; the English patch will not write through it.",
                        false,
                    ));
                }
                if !metadata.file_type().is_dir() {
                    return Err(optional_patch_error(
                        "optional_patch_unsafe_path",
                        "Cache.Windows is not a normal directory.",
                        false,
                    ));
                }
                return Ok(path);
            }
            Err(optional_patch_error(
                "optional_patch_cache_directory_missing",
                "This installed build has no Cache.Windows folder for the English patch.",
                false,
            ))
        }
        _ => Err(optional_patch_error(
            "optional_patch_policy_invalid",
            format!("Unsupported optional English patch destination {destination:?}."),
            false,
        )),
    }
}

fn optional_patch_manifest_path(destination: &str, relative: &str) -> String {
    if destination == "Cache.Windows" {
        format!("Cache.Windows/{relative}")
    } else {
        relative.to_owned()
    }
}

fn ensure_optional_patch_target(
    destination_directory: &Path,
    relative: &str,
) -> Result<PathBuf, SessionCommandError> {
    let parts: Vec<&str> = relative.split('/').collect();
    let mut current = destination_directory.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let last = index + 1 == parts.len();
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if crate::file_ops::is_forbidden_link_reparse(&current, &metadata) {
                    return Err(optional_patch_error(
                        "optional_patch_unsafe_path",
                        format!(
                            "The optional patch target {relative} contains a link or reparse point."
                        ),
                        false,
                    ));
                }
                if last {
                    if !metadata.file_type().is_file() {
                        return Err(optional_patch_error(
                            "optional_patch_unsafe_path",
                            format!("The optional patch target {relative} is not a normal file."),
                            false,
                        ));
                    }
                } else if !metadata.file_type().is_dir() {
                    return Err(optional_patch_error(
                        "optional_patch_unsafe_path",
                        format!(
                            "The optional patch target folder for {relative} is not a directory."
                        ),
                        false,
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !last {
                    fs::create_dir(&current).map_err(|create_error| {
                        optional_patch_error(
                            "optional_patch_apply_failed",
                            format!(
                                "Could not create the optional patch target folder: {create_error}"
                            ),
                            true,
                        )
                    })?;
                    let metadata = fs::symlink_metadata(&current).map_err(|inspect_error| {
                        optional_patch_error(
                            "optional_patch_apply_failed",
                            format!("Could not inspect the optional patch target folder: {inspect_error}"),
                            true,
                        )
                    })?;
                    if !metadata.file_type().is_dir()
                        || crate::file_ops::is_forbidden_link_reparse(&current, &metadata)
                    {
                        return Err(optional_patch_error(
                            "optional_patch_unsafe_path",
                            "An optional patch target folder is not a normal directory.",
                            false,
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not inspect optional patch target {relative}: {error}"),
                    true,
                ));
            }
        }
    }
    Ok(current)
}

/// Apply an already downloaded and pinned optional patch to one installed
/// instance. The caller holds `MAINTENANCE_LOCK`; the lower-level entry point is
/// public to the crate so tests can apply a synthetic archive without network.
pub(crate) fn apply_optional_build_patch_in_root(
    root: &Path,
    instance_id: &str,
    user_policy: &UserInstallPolicy,
    archive: &Path,
    seven_zip: &Path,
    operation_id: &str,
) -> Result<OptionalBuildPatchReceipt, SessionCommandError> {
    validate_operation_id(operation_id).map_err(|error| {
        optional_patch_error("optional_patch_invalid_operation", error.message, false)
    })?;
    let context = resolve_optional_patch_context(root, instance_id, user_policy)?;
    if context.already_applied {
        return Ok(context.receipt(instance_id, true, Vec::new()));
    }
    validate_optional_patch_layout(&context.patch.layout).map_err(|message| {
        optional_patch_error(
            "optional_patch_policy_invalid",
            format!("The pinned optional patch layout is invalid: {message}"),
            false,
        )
    })?;
    if verify_installed(&context.instance_directory, false).status != "ok" {
        return Err(optional_patch_error(
            "optional_patch_instance_damaged",
            "This installed build has files that need attention. Verify or repair it before installing the English patch.",
            false,
        ));
    }
    let patch = context.patch.clone();
    let destination_directory =
        resolve_optional_patch_destination(&context.instance_directory, &patch.layout.destination)?;
    verify_optional_patch_archive(archive, &patch)?;
    if !regular_file(seven_zip) {
        return Err(optional_patch_error(
            "optional_patch_tool_invalid",
            "The pinned 7-Zip executable is missing or is not a normal file.",
            false,
        ));
    }
    crate::toolchain::verify_seven_zip_tool(seven_zip).map_err(|message| {
        optional_patch_error(
            "optional_patch_tool_invalid",
            format!("The pinned 7-Zip executable failed verification: {message}"),
            false,
        )
    })?;
    let layout = LauncherLayout::new(root);
    let work_root = layout.work_installs_dir();
    fs::create_dir_all(&work_root).map_err(|error| {
        optional_patch_error(
            "optional_patch_apply_failed",
            format!("Could not create optional patch scratch: {error}"),
            true,
        )
    })?;
    ensure_normal_patch_directory(&work_root, "The work scratch folder")?;
    let work_directory = work_root.join(operation_id);
    if work_directory.exists() {
        return Err(optional_patch_error(
            "optional_patch_work_exists",
            "An optional patch scratch folder with this operation ID already exists.",
            true,
        ));
    }
    fs::create_dir(&work_directory).map_err(|error| {
        optional_patch_error(
            "optional_patch_apply_failed",
            format!("Could not create optional patch scratch: {error}"),
            true,
        )
    })?;
    let result = (|| -> Result<OptionalBuildPatchReceipt, SessionCommandError> {
        let scratch = work_directory.join("extract");
        let listing =
            crate::legacy_fixes::list_overlay_archive(seven_zip, archive).map_err(|error| {
                optional_patch_error(
                    "optional_patch_archive_invalid",
                    format!("Could not list the optional patch archive: {error}"),
                    false,
                )
            })?;
        let members =
            crate::archive_safety::validate_seven_zip_listing(&listing).map_err(|error| {
                optional_patch_error(
                    "optional_patch_layout_invalid",
                    format!("The optional patch archive listing is unsafe: {error}"),
                    false,
                )
            })?;
        validate_optional_patch_members(&members, &patch)?;
        crate::legacy_fixes::extract_overlay_archive(seven_zip, archive, &scratch, None).map_err(
            |error| {
                optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not extract the optional patch archive: {error}"),
                    true,
                )
            },
        )?;
        validate_extracted_optional_patch(&scratch, &patch)?;
        let mut updates = Vec::with_capacity(patch.layout.files.len());
        for expected in &patch.layout.files {
            if !expected.deploy {
                continue;
            }
            let source = patch_relative_path(&scratch, &expected.path);
            let target = ensure_optional_patch_target(&destination_directory, &expected.path)?;
            let deployed = crate::bootstrapper_updates::deploy_verified_file(
                &source,
                &target,
                &expected.sha256,
            )
            .map_err(|error| {
                optional_patch_error(
                    "optional_patch_apply_failed",
                    format!("Could not apply {}: {error}", expected.path),
                    true,
                )
            })?;
            if deployed != expected.size_bytes {
                return Err(optional_patch_error(
                    "optional_patch_apply_failed",
                    format!(
                        "{} changed size while applying the optional patch.",
                        expected.path
                    ),
                    true,
                ));
            }
            updates.push((
                optional_patch_manifest_path(&patch.layout.destination, &expected.path),
                deployed,
                expected.sha256.clone(),
            ));
        }
        record_optional_patch_applied(
            &context.instance_directory,
            &patch.id,
            &patch.sha256,
            &updates,
        )
        .map_err(|error| {
            optional_patch_error(
                "optional_patch_manifest_update_failed",
                format!("Could not update the installed integrity record: {error}"),
                true,
            )
        })?;
        let verification = verify_installed(&context.instance_directory, false);
        if verification.status != "ok" {
            return Err(optional_patch_error(
                "optional_patch_manifest_update_failed",
                "The installed build did not pass integrity verification after applying the English patch.",
                false,
            ));
        }
        let updated_files = updates.into_iter().map(|(path, _, _)| path).collect();
        Ok(context.receipt(instance_id, false, updated_files))
    })();
    cleanup_work_directory(root, &work_directory);
    result
}

/// One-click optional English patch for a supported installed user build.
/// Uses the shared resumable downloader, verifies the pinned archive and
/// 7-Zip tool, then atomically overlays each verified member over the build.
#[tauri::command]
pub async fn install_optional_build_patch(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<OptionalBuildPatchReceipt, SessionCommandError> {
    ensure_configured(paths.as_ref(), "installing the optional build patch")?;
    validate_instance_id(&instance_id).map_err(|error| {
        optional_patch_error("optional_patch_invalid_instance", error.message, false)
    })?;
    sessions.reap_exited_game().await;
    ensure_optional_patch_allowed(jobs.has_active(), sessions.is_occupied().await)?;
    let Ok(_maintenance_guard) = MAINTENANCE_LOCK.try_lock() else {
        return Err(optional_patch_error(
            "optional_patch_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    ensure_optional_patch_allowed(jobs.has_active(), sessions.is_occupied().await)?;
    let root = paths.root();
    let user_policy = policy().map_err(|error| {
        optional_patch_error(
            "optional_patch_policy_invalid",
            format!("The optional English patch policy is invalid: {error}"),
            false,
        )
    })?;
    let resolve_root = root.clone();
    let resolve_id = instance_id.clone();
    let context = tokio::task::spawn_blocking(move || {
        resolve_optional_patch_context(&resolve_root, &resolve_id, user_policy)
    })
    .await
    .map_err(|error| {
        optional_patch_error(
            "optional_patch_worker_failed",
            format!("Checking the installed build stopped unexpectedly: {error}"),
            true,
        )
    })??;
    if context.already_applied {
        return Ok(context.receipt(&instance_id, true, Vec::new()));
    }
    let cache_root = root.clone();
    let cache_file = context.patch.cache_file.clone();
    let destination = tokio::task::spawn_blocking(move || {
        prepare_optional_patch_download(&cache_root, &cache_file)
    })
    .await
    .map_err(|error| {
        optional_patch_error(
            "optional_patch_worker_failed",
            format!("Preparing the English patch download stopped unexpectedly: {error}"),
            true,
        )
    })??;
    let patch = context.patch.clone();
    let summary = download(
        &DownloadRequest {
            url: patch.url.clone(),
            destination: destination.clone(),
            expected_size: Some(patch.size_bytes),
            expected_sha256: Some(patch.sha256.clone()),
        },
        None,
        |_| {},
    )
    .await
    .map_err(|error| {
        optional_patch_error(
            "optional_patch_download_failed",
            format!("Could not download the {}: {error}", patch.label),
            error.retryable,
        )
    })?;
    if summary.bytes != patch.size_bytes || !summary.sha256.eq_ignore_ascii_case(&patch.sha256) {
        return Err(optional_patch_error(
            "optional_patch_archive_invalid",
            "The downloaded English patch did not match its pinned size and SHA-256.",
            false,
        ));
    }
    let toolchain = crate::toolchain::load_toolchain_policy().map_err(|error| {
        optional_patch_error(
            "optional_patch_tool_invalid",
            format!("The bundled setup-tool policy is invalid: {error}"),
            false,
        )
    })?;
    let seven_zip =
        root_relative_path(&root, &toolchain.seven_zip_executable).map_err(|error| {
            optional_patch_error("optional_patch_tool_invalid", error.message, false)
        })?;
    let operation_id = format!(
        "optional-patch-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let apply_root = root;
    let apply_id = instance_id;
    tokio::task::spawn_blocking(move || {
        apply_optional_build_patch_in_root(
            &apply_root,
            &apply_id,
            user_policy,
            &destination,
            &seven_zip,
            &operation_id,
        )
    })
    .await
    .map_err(|error| {
        optional_patch_error(
            "optional_patch_worker_failed",
            format!("Applying the English patch stopped unexpectedly: {error}"),
            true,
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_service::{InstallObserver, InstallProgress};
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::time::SystemTime;
    use tempfile::tempdir;

    fn hash_bytes(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn seed_snapshot() -> openwf_core::catalog::CatalogSnapshot {
        serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
            .expect("bundled seed snapshot")
    }

    fn seed_entries() -> Vec<CatalogEntry> {
        seed_snapshot().entries
    }

    fn seed_entry(stable_id: &str) -> CatalogEntry {
        seed_entries()
            .into_iter()
            .find(|entry| entry.stable_id == stable_id)
            .unwrap_or_else(|| panic!("missing seed row {stable_id}"))
    }

    fn snapshot_tree(root: &Path) -> Vec<(String, bool, Vec<u8>, Option<SystemTime>)> {
        let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
        let mut snapshot = Vec::new();
        while let Some((directory, relative_dir)) = pending.pop() {
            for entry in fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let relative = relative_dir.join(entry.file_name());
                let metadata = fs::symlink_metadata(entry.path()).unwrap();
                if metadata.file_type().is_dir() {
                    snapshot.push((
                        relative.to_string_lossy().into_owned(),
                        true,
                        Vec::new(),
                        None,
                    ));
                    pending.push((entry.path(), relative));
                } else {
                    let modified = metadata.modified().ok();
                    snapshot.push((
                        relative.to_string_lossy().into_owned(),
                        false,
                        fs::read(entry.path()).unwrap(),
                        modified,
                    ));
                }
            }
        }
        snapshot.sort_by(|left, right| left.0.cmp(&right.0));
        snapshot
    }

    fn write_tool(path: &Path, bytes: &[u8]) -> ImportToolInput {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        ImportToolInput {
            source: path.to_path_buf(),
            expected_sha256: hash_bytes(bytes),
            expected_size: Some(bytes.len() as u64),
        }
    }

    fn write_synthetic_game(root: &Path, executable: &str, large: bool) {
        fs::create_dir_all(root.join("payload")).unwrap();
        fs::write(root.join(executable), b"synthetic game executable payload").unwrap();
        fs::write(
            root.join("payload").join("asset.bin"),
            b"synthetic immutable asset",
        )
        .unwrap();
        if large {
            fs::write(
                root.join("payload").join("large.bin"),
                vec![b'L'; 4 * 1024 * 1024],
            )
            .unwrap();
        }
    }

    fn save_hotfix_state(root: &Path, bootstrapper: &ImportToolInput, hotfix: &[u8]) {
        let cached = root.join("OpenWF-Core/Bootstrapper/Hotfix.owf");
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, hotfix).unwrap();
        let mut state = crate::bootstrapper_updates::load_state(root).unwrap();
        state.sha256 = bootstrapper.expected_sha256.clone();
        state.hotfix = "synthetic-hotfix".to_owned();
        state.hotfix_sha256 = hash_bytes(hotfix);
        crate::bootstrapper_updates::save_state_for_test(root, &state).unwrap();
    }

    struct NoSideloadRunner;

    impl SideloadRunner for NoSideloadRunner {
        fn transform(&self, _executable: &Path, _target: &Path) -> Result<(), String> {
            Err("Sideloadify must not run for a target that does not require it".to_owned())
        }
    }

    struct RecordingSideloadRunner {
        calls: RefCell<Vec<(PathBuf, PathBuf)>>,
        suffix: Vec<u8>,
    }

    impl SideloadRunner for RecordingSideloadRunner {
        fn transform(&self, executable: &Path, target: &Path) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push((executable.to_path_buf(), target.to_path_buf()));
            let mut bytes = fs::read(target).map_err(|error| error.to_string())?;
            bytes.extend_from_slice(&self.suffix);
            fs::write(target, bytes).map_err(|error| error.to_string())
        }
    }

    struct CancelAfterObserver {
        handle: Arc<JobHandle>,
        threshold: u64,
    }

    impl InstallObserver for CancelAfterObserver {
        fn report(&self, progress: InstallProgress) {
            self.handle.update(
                progress.phase,
                progress.message,
                progress.bytes_done,
                progress.bytes_total,
            );
            if progress
                .bytes_done
                .is_some_and(|done| done >= self.threshold)
            {
                self.handle.request_cancel();
            }
        }

        fn is_cancelled(&self) -> bool {
            self.handle.is_cancelled()
        }
    }

    #[test]
    fn open_magnet_link_accepts_only_valid_catalog_user_magnets() {
        let entries = seed_entries();
        let chosen = entries
            .iter()
            .find(|entry| entry.stable_id == "user:39.1.2")
            .unwrap();
        let captured = RefCell::new(None::<String>);
        open_magnet_link_with("user:39.1.2", &entries, |uri| {
            *captured.borrow_mut() = Some(uri.to_owned());
            Ok(())
        })
        .expect("valid catalog magnet opens");
        assert_eq!(captured.borrow().as_deref(), chosen.magnet_uri.as_deref());

        for id in ["user:5.1.0", "user:5.2.0"] {
            open_magnet_link_with(id, &entries, |_| Ok(()))
                .expect("verified Beta 2 build hands its magnet to the client");
        }
        assert_eq!(
            open_magnet_link_with("user:missing", &entries, |_| panic!("must not open"))
                .unwrap_err()
                .code,
            "magnet_catalog_missing"
        );
        let steam = entries
            .iter()
            .find(|entry| entry.kind == CatalogKind::SteamRelease)
            .unwrap();
        assert_eq!(
            open_magnet_link_with(&steam.stable_id, &entries, |_| panic!("must not open"))
                .unwrap_err()
                .code,
            "magnet_not_user_installation"
        );

        let mut missing = chosen.clone();
        missing.magnet_uri = None;
        assert_eq!(
            open_magnet_link_with("user:39.1.2", &[missing], |_| panic!("must not open"))
                .unwrap_err()
                .code,
            "magnet_uri_missing"
        );
        for bad in [
            "magnet:?xt=urn:btih:abc&dn=short",
            "magnet:?dn=no-info-hash",
            "https://example.invalid/not-a-magnet",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{0000}",
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        ] {
            let mut invalid = chosen.clone();
            invalid.magnet_uri = Some(bad.to_owned());
            let error =
                open_magnet_link_with("user:39.1.2", &[invalid], |_| panic!("must not open"))
                    .unwrap_err();
            assert_eq!(error.code, "magnet_uri_invalid", "{bad:?}");
        }
        let mut valid = chosen.clone();
        valid.magnet_uri = Some(
            "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Build".to_owned(),
        );
        open_magnet_link_with("user:39.1.2", &[valid], |_| Ok(())).expect("uppercase hash opens");
        let mut uppercase_scheme = chosen.clone();
        uppercase_scheme.magnet_uri = Some(
            "MAGNET:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=Build".to_owned(),
        );
        open_magnet_link_with("user:39.1.2", &[uppercase_scheme], |_| Ok(()))
            .expect("uppercase magnet scheme opens");
        let error = open_magnet_link_with("user:39.1.2", &entries, |_| {
            Err("no registered handler".to_owned())
        })
        .unwrap_err();
        assert_eq!(error.code, "magnet_open_failed");
        assert_eq!(error.detail.as_deref(), Some("no registered handler"));
    }

    #[test]
    fn embedded_policy_pins_official_32bitstrapper_and_keeps_required_rows_unsupported() {
        let policy = policy().expect("embedded policy");
        assert_eq!(policy.schema_version, USER_INSTALL_FIXES_SCHEMA_VERSION);
        assert_eq!(policy.special_runtimes.len(), 3);
        let runtime = &policy.special_runtimes[0];
        assert_eq!(runtime.stable_id, "user:13.1.1");
        assert_eq!(runtime.version, "13.1.1");
        assert_eq!(runtime.label, "32-Bitstrapper 0.2.0");
        assert_eq!(runtime.executable_name, "Warframe.exe");
        assert_eq!(runtime.bootstrapper_dll.as_deref(), Some("version.dll"));
        let archive = runtime.archive.as_ref().expect("32-Bitstrapper archive");
        assert_eq!(archive.url, THIRTY_TWO_BITSTRAPPER_URL);
        assert_eq!(
            archive.url,
            "https://github.com/Sainan/32-bitstrapper/releases/download/0.2.0/32-bitstrapper.7z"
        );
        assert_eq!(archive.size_bytes, THIRTY_TWO_BITSTRAPPER_SIZE);
        assert_eq!(
            archive.sha256,
            "7ba183539cb8a909e37484ba636d07e9ab45f46fee3b1e1637931282a1ffd346"
        );
        assert_eq!(
            runtime
                .files
                .iter()
                .map(|file| (file.name.as_str(), file.size_bytes, file.sha256.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "32-bitstrapper.asi",
                    157_184,
                    "2a76a59993657a7dc5c89a59a5bce5afe588f94b6c56fab1910c543d2e1d14c6",
                ),
                (
                    "version.dll",
                    2_374_656,
                    "a5a966d91170a11e7b727036958551700c8b515eb231fc652e06816d6da59862",
                ),
            ]
        );
        let unsupported: HashSet<&str> = policy
            .unsupported
            .iter()
            .map(|row| row.stable_id.as_str())
            .collect();
        assert_eq!(unsupported, HashSet::from(["cafe:19.0.3"]));
        for (id, version, fallback) in [
            ("user:5.1.0", "5.1.0", "2012.12.31.16.20/"),
            ("user:5.2.0", "5.2.0", "2013.01.04.10.41/"),
        ] {
            let beta = policy
                .special_runtime_for(id, version)
                .unwrap()
                .expect("verified Beta 2 runtime");
            assert_eq!(beta.executable_name, "Warframe.exe");
            assert_eq!(beta.bootstrapper_dll, None);
            assert_eq!(beta.archive, None);
            assert!(beta.files.is_empty());
            assert_eq!(
                beta.launch_arguments,
                vec![
                    "-webserver:http://127.0.0.1:{httpPort}/api/".to_owned(),
                    "-language:{language}".to_owned(),
                    "-fullscreen:{fullscreen}".to_owned(),
                ]
            );
            assert_eq!(beta.server_fallback_build_label.as_deref(), Some(fallback));
        }
        let snapshot = seed_snapshot();
        for id in ["user:5.1.0", "user:5.2.0", "cafe:19.0.3"] {
            assert!(snapshot.entries.iter().any(|entry| entry.stable_id == id));
        }
        let row = snapshot
            .entries
            .iter()
            .find(|entry| entry.stable_id == "user:13.1.1")
            .unwrap();
        assert_eq!(row.build_label.as_deref(), Some("2014.04.23.18.00"));
        assert_eq!(row.kind, CatalogKind::UserInstallation);

        let original: serde_json::Value = serde_json::from_str(USER_INSTALL_FIXES_JSON).unwrap();
        let rejects = |mutate: &dyn Fn(&mut serde_json::Value)| {
            let mut value = original.clone();
            mutate(&mut value);
            assert!(
                UserInstallPolicy::from_json(&value.to_string()).is_err(),
                "mutation should be rejected: {value}"
            );
        };
        rejects(&|value| value["unexpected"] = serde_json::json!(true));
        rejects(&|value| {
            value["specialRuntimes"][0]["archive"]["url"] =
                serde_json::json!("https://example.invalid/32-bitstrapper.7z")
        });
        rejects(&|value| {
            value["specialRuntimes"][0]["archive"]["sizeBytes"] = serde_json::json!(123)
        });
        rejects(&|value| {
            value["specialRuntimes"][0]["archive"]["sha256"] = serde_json::json!("abc")
        });
        rejects(&|value| {
            value["specialRuntimes"][0]["archive"]["cacheFile"] =
                serde_json::json!(r"..\outside.7z")
        });
        rejects(&|value| {
            let duplicate = value["specialRuntimes"][0]["files"][0].clone();
            value["specialRuntimes"][0]["files"]
                .as_array_mut()
                .unwrap()
                .push(duplicate)
        });
        rejects(&|value| value["specialRuntimes"][0]["unexpected"] = serde_json::json!(true));
        rejects(&|value| value["unsupported"] = serde_json::json!([]));
        rejects(&|value| {
            value["specialRuntimes"][1]["executableName"] = serde_json::json!("Warframe.x64.exe")
        });
        rejects(&|value| {
            value["specialRuntimes"][1]["launchArguments"] =
                serde_json::json!(["-language:{unknown}"])
        });
        rejects(&|value| {
            value["specialRuntimes"][1]["serverFallbackBuildLabel"] =
                serde_json::json!("../outside/")
        });
    }

    #[test]
    fn source_validation_accepts_direct_root_and_single_wrapper() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();

        let direct = temp.path().join("download-direct");
        write_synthetic_game(&direct, "Warframe.x64.exe", false);
        let resolved = resolve_user_install_source(&launcher, &direct, "Warframe.x64.exe")
            .expect("direct game root");
        assert_eq!(resolved.game_root, direct);

        let wrapped = temp.path().join("download-wrapped");
        let game = wrapped.join("Warframe 19.5.3");
        write_synthetic_game(&game, "Warframe.x64.exe", false);
        fs::write(wrapped.join("README.txt"), b"stray non-game file").unwrap();
        let resolved = resolve_user_install_source(&launcher, &wrapped, "Warframe.x64.exe")
            .expect("single wrapped child");
        assert_eq!(resolved.game_root, game);

        let missing = temp.path().join("missing-exe");
        fs::create_dir_all(missing.join("assets")).unwrap();
        fs::write(missing.join("assets").join("data.bin"), b"no executable").unwrap();
        let error = resolve_user_install_source(&launcher, &missing, "Warframe.x64.exe")
            .expect_err("missing executable");
        assert_eq!(error.code, "user_import_executable_missing");
        assert!(error.message.contains("Warframe.x64.exe"));

        let ambiguous = temp.path().join("ambiguous");
        write_synthetic_game(&ambiguous.join("one"), "Warframe.x64.exe", false);
        write_synthetic_game(&ambiguous.join("two"), "Warframe.x64.exe", false);
        let error = resolve_user_install_source(&launcher, &ambiguous, "Warframe.x64.exe")
            .expect_err("multiple candidate children");
        assert_eq!(error.code, "user_import_wrapper_ambiguous");
    }

    #[test]
    fn source_validation_rejects_partial_markers_reparse_points_and_protected_roots() {
        let temp = tempdir().unwrap();
        let launcher = temp.path().join("launcher");
        fs::create_dir_all(&launcher).unwrap();
        for marker in [".!qB", ".part", ".bc!", ".utpart", ".!ut", ".crdownload"] {
            let source = temp
                .path()
                .join(format!("partial-{}", marker.replace(['.', '!'], "")));
            write_synthetic_game(&source, "Warframe.x64.exe", false);
            fs::write(
                source.join("payload").join(format!("asset{marker}")),
                b"still downloading",
            )
            .unwrap();
            let error = resolve_user_install_source(&launcher, &source, "Warframe.x64.exe")
                .expect_err("partial download marker");
            assert_eq!(error.code, "user_import_torrent_incomplete", "{marker}");
            assert!(
                error
                    .message
                    .contains("Wait until your torrent client finishes")
            );
            assert!(error.message.contains(marker));
        }
        let upper = temp.path().join("partial-upper");
        write_synthetic_game(&upper, "Warframe.x64.exe", false);
        fs::write(
            upper.join("payload").join("ASSET.PART"),
            b"case-insensitive partial marker",
        )
        .unwrap();
        assert_eq!(
            resolve_user_install_source(&launcher, &upper, "Warframe.x64.exe")
                .unwrap_err()
                .code,
            "user_import_torrent_incomplete"
        );

        let source = temp.path().join("junction-download");
        write_synthetic_game(&source, "Warframe.x64.exe", false);
        let target = temp.path().join("outside-target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("outside.txt"), b"must not be followed").unwrap();
        let junction = source.join("payload").join("linked");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "junction fixture");
        let error = resolve_user_install_source(&launcher, &source, "Warframe.x64.exe")
            .expect_err("junction inside the selected tree");
        assert_eq!(error.code, "user_import_source_reparse");
        assert!(error.message.contains("linked"));
        fs::remove_dir(&junction).unwrap();
        assert!(target.join("outside.txt").is_file());

        for protected in ["Games", "Mods", "OpenWF-Core", "Launcher"] {
            let nested = launcher.join(protected).join("downloaded-build");
            write_synthetic_game(&nested, "Warframe.x64.exe", false);
            let error = resolve_user_install_source(&launcher, &nested, "Warframe.x64.exe")
                .expect_err("managed folder must not be imported as source");
            assert_eq!(error.code, "user_import_source_protected", "{protected}");
            assert!(error.message.contains(protected));
        }
        let alias_parent = temp.path().join("alias-parent-to-instance");
        let instances_root = launcher.join("Games");
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&alias_parent)
            .arg(&instances_root)
            .status()
            .unwrap();
        assert!(status.success(), "alias junction fixture");
        let inside_via_junction = alias_parent.join("downloaded-build");
        let error =
            resolve_user_install_source(&launcher, &inside_via_junction, "Warframe.x64.exe")
                .expect_err("junction alias into protected root");
        assert_eq!(error.code, "user_import_source_protected");
        fs::remove_dir(&alias_parent).unwrap();
    }

    #[test]
    fn import_rejects_non_user_and_unsupported_rows_with_their_archive_notes() {
        let id = "cafe:19.0.3";
        let entry = seed_entry(id);
        let error = validate_importable_entry(&entry).unwrap_err();
        assert_eq!(error.code, "userInstallUnsupported", "{id}");
        if !entry.notes.is_empty() {
            assert!(error.message.contains(&entry.notes), "{id}");
        }
        assert!(
            seed_entry("cafe:19.0.3").notes.trim().is_empty(),
            "the Café archive note is empty in the bundled catalog and must not be invented"
        );
        let steam = seed_entries()
            .into_iter()
            .find(|entry| entry.kind == CatalogKind::SteamRelease)
            .unwrap();
        let error = validate_importable_entry(&steam).unwrap_err();
        assert_eq!(error.code, "user_import_not_user_installation");
        let target = resolve_user_import_target(&seed_entry("user:13.1.1"), policy().unwrap())
            .expect("verified 32-bit runtime supports this row");
        assert_eq!(target.executable_name, "Warframe.exe");
        assert_eq!(target.bootstrapper_dll.as_deref(), Some("version.dll"));
        assert!(!target.sideload_required);
        for id in ["user:5.1.0", "user:5.2.0"] {
            let entry = seed_entry(id);
            validate_importable_entry(&entry).expect("Beta 2 user installation is supported");
            let target = resolve_user_import_target(&entry, policy().unwrap()).unwrap();
            assert_eq!(target.executable_name, "Warframe.exe");
            assert_eq!(target.bootstrapper_dll, None);
            assert!(!target.sideload_required);
        }
    }

    #[test]
    fn synthetic_user_import_copies_verifies_fixes_launches_and_quick_repairs_without_source_changes()
     {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        fs::create_dir_all(&root).unwrap();
        let download = temp.path().join("download");
        let game = download.join("Warframe 19.5.3");
        write_synthetic_game(&game, "Warframe.x64.exe", false);
        fs::write(
            download.join("README.txt"),
            b"outside wrapper stays untouched",
        )
        .unwrap();
        let before_source = snapshot_tree(&download);

        let boot_bytes = b"synthetic verified Bootstrapper bytes";
        let boot = write_tool(
            &root.join("OpenWF-Core/Bootstrapper/dwmapi.dll"),
            boot_bytes,
        );
        let hotfix_bytes = b"synthetic active cached Hotfix.owf";
        save_hotfix_state(&root, &boot, hotfix_bytes);
        let hotfix_source = root.join("OpenWF-Core/Bootstrapper/Hotfix.owf");
        let context = UserImportContext {
            policy: policy().unwrap(),
            bootstrapper: Some(boot.clone()),
            sideloadify: None,
            seven_zip: None,
            hotfix: Some(ImportHotfixInput {
                source: hotfix_source,
                expected_sha256: hash_bytes(hotfix_bytes),
                size_bytes: hotfix_bytes.len() as u64,
            }),
        };
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
            suffix: b"unused".to_vec(),
        };
        let entry = seed_entry("user:19.5.3");
        let receipt = execute_user_install_import(
            &root,
            &entry,
            &download,
            "user-import-old-build",
            &context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect("synthetic older user installation imports");
        assert_eq!(receipt.catalog_id, "user:19.5.3");
        assert_eq!(receipt.executable_name, "Warframe.x64.exe");
        assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert_eq!(receipt.install_kind, INSTALL_KIND_USER_IMPORT);
        assert!(
            runner.calls.borrow().is_empty(),
            "older build must not run Sideloadify"
        );
        assert!(
            !root.join("Launcher/work/installs").exists(),
            "work scratch must be removed"
        );
        assert!(
            !crate::layout::LauncherLayout::new(&root)
                .work_dir()
                .exists(),
            "empty Launcher\\work tree must be removed after user import"
        );
        assert_eq!(
            before_source,
            snapshot_tree(&download),
            "source stays byte-for-byte untouched"
        );

        let final_directory = root.join("Games").join("19.5.3");
        assert_eq!(receipt.instance_directory, final_directory);
        assert_eq!(
            fs::read(final_directory.join("wtsapi32.dll")).unwrap(),
            boot_bytes
        );
        assert!(!final_directory.join("dwmapi.dll").exists());
        assert_eq!(
            fs::read(final_directory.join("OpenWF/Hotfix.owf")).unwrap(),
            hotfix_bytes
        );
        assert_eq!(
            fs::read(final_directory.join("Warframe.x64.exe")).unwrap(),
            b"synthetic game executable payload"
        );
        assert_eq!(
            fs::read(final_directory.join("payload/asset.bin")).unwrap(),
            b"synthetic immutable asset"
        );
        let manifest = crate::installed_manifest::load_manifest(&final_directory).unwrap();
        assert_eq!(manifest.executable_name, "Warframe.x64.exe");
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
        assert_eq!(manifest.supported_languages, vec!["en"]);
        assert_eq!(manifest.supported_graphics_drivers, vec!["dx9", "dx11"]);
        assert_eq!(manifest.install_kind, INSTALL_KIND_USER_IMPORT);
        assert!(!manifest.sideload_required);
        let raw: serde_json::Value = serde_json::from_slice(
            &fs::read(final_directory.join(INSTALLED_MANIFEST_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["executableName"], "Warframe.x64.exe");
        assert_eq!(raw["supportedLanguages"], serde_json::json!(["en"]));
        assert_eq!(
            raw["supportedGraphicsDrivers"],
            serde_json::json!(["dx9", "dx11"])
        );
        assert_eq!(raw["installKind"], "userInstallationImport");
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        let launch = crate::launch_service::prepare_game_launch(
            &final_directory,
            &root.join("profile"),
            18080,
            18443,
        )
        .expect("launch preflight accepts the imported build");
        assert_eq!(launch.executable_name, "Warframe.x64.exe");
        assert!(launch.arguments.is_empty());
        assert_eq!(launch.endpoints.http_port, 18080);
        assert!(
            final_directory
                .join("OpenWF")
                .join("Client Config.json")
                .is_file()
        );

        let repair = crate::quick_repair::quick_repair_in_root(&root, "19.5.3")
            .expect("Quick Repair handles the imported build");
        assert!(
            repair
                .actions
                .iter()
                .any(|item| item.component == "bootstrapper" && item.action == "verified"),
            "{:?}",
            repair.actions
        );
        assert!(
            repair
                .actions
                .iter()
                .any(|item| item.component == "hotfix" && item.action == "verified")
        );
        assert!(
            !repair
                .warnings
                .iter()
                .any(|warning| warning.contains("wtsapi32.dll") || warning.contains("Hotfix.owf"))
        );
        fs::remove_file(final_directory.join("wtsapi32.dll")).unwrap();
        let repaired = crate::quick_repair::quick_repair_in_root(&root, "19.5.3")
            .expect("Quick Repair restores the imported Bootstrapper");
        assert!(
            repaired
                .actions
                .iter()
                .any(|item| item.component == "bootstrapper"
                    && item.action == "restored"
                    && item.path.ends_with("wtsapi32.dll"))
        );
        assert_eq!(
            fs::read(final_directory.join("wtsapi32.dll")).unwrap(),
            boot_bytes
        );
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        assert_eq!(before_source, snapshot_tree(&download));
    }

    #[test]
    fn synthetic_modern_user_import_runs_sideloadify_before_staging_and_records_restrictions() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        fs::create_dir_all(&root).unwrap();
        let source = temp.path().join("download");
        write_synthetic_game(&source, "Warframe.x64.exe", false);
        let before_source = snapshot_tree(&source);
        let boot_bytes = b"synthetic dwmapi bytes";
        let boot = write_tool(
            &root.join("OpenWF-Core/Bootstrapper/dwmapi.dll"),
            boot_bytes,
        );
        let sideload_bytes = b"synthetic Sideloadify tool stand-in";
        let sideload = write_tool(
            &root.join("Launcher/tools/sideloadify/sideloadify-cli.exe"),
            sideload_bytes,
        );
        let context = UserImportContext {
            policy: policy().unwrap(),
            bootstrapper: Some(boot.clone()),
            sideloadify: Some(sideload.clone()),
            seven_zip: None,
            hotfix: None,
        };
        let runner = RecordingSideloadRunner {
            calls: RefCell::new(Vec::new()),
            suffix: b"-sideloadified".to_vec(),
        };
        let entry = seed_entry("user:39.1.2");
        let receipt = execute_user_install_import(
            &root,
            &entry,
            &source,
            "user-import-modern",
            &context,
            &crate::install_service::NoopInstallObserver,
            &runner,
        )
        .expect("modern user installation imports");
        assert_eq!(runner.calls.borrow().len(), 1);
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].0, sideload.source);
        assert_eq!(
            calls[0].1.file_name().and_then(|name| name.to_str()),
            Some("Warframe.x64.exe")
        );
        drop(calls);
        let final_directory = root.join("Games/39.1.2");
        assert_eq!(receipt.executable_name, "Warframe.x64.exe");
        assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("dwmapi.dll"));
        assert_eq!(
            fs::read(final_directory.join("Warframe.x64.exe")).unwrap(),
            b"synthetic game executable payload-sideloadified"
        );
        assert_eq!(
            fs::read(final_directory.join("dwmapi.dll")).unwrap(),
            boot_bytes
        );
        let manifest = crate::installed_manifest::load_manifest(&final_directory).unwrap();
        assert!(manifest.sideload_required);
        assert_eq!(manifest.executable_name, "Warframe.x64.exe");
        assert_eq!(manifest.supported_languages, vec!["en"]);
        assert_eq!(manifest.supported_graphics_drivers, vec!["dx11"]);
        assert_eq!(manifest.install_kind, INSTALL_KIND_USER_IMPORT);
        assert_eq!(
            manifest
                .files
                .iter()
                .find(|file| file.path == "Warframe.x64.exe")
                .unwrap()
                .sha256,
            hash_bytes(b"synthetic game executable payload-sideloadified")
        );
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        assert!(
            crate::launch_service::prepare_game_launch(
                &final_directory,
                &root.join("profile"),
                18080,
                18443,
            )
            .is_ok()
        );
        assert!(!root.join("Launcher/work/installs").exists());
        assert_eq!(before_source, snapshot_tree(&source));
    }

    #[test]
    fn synthetic_13_1_1_import_extracts_32bitstrapper_launches_and_quick_repairs() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        fs::create_dir_all(&root).unwrap();
        let source = temp.path().join("download-13.1.1");
        write_synthetic_game(&source, "Warframe.exe", false);
        let asi_bytes = b"synthetic 32-bitstrapper.asi bytes";
        let dll_bytes = b"synthetic 32-bit version.dll proxy bytes";
        let archive_source = temp.path().join("runtime-archive-source");
        fs::create_dir_all(&archive_source).unwrap();
        fs::write(archive_source.join("32-bitstrapper.asi"), asi_bytes).unwrap();
        fs::write(archive_source.join("version.dll"), dll_bytes).unwrap();
        let seven_zip = crate::legacy_fixes::test_seven_zip();
        let archive = root.join("Launcher/cache/fixes/32bit-synthetic.7z");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let status = Command::new(&seven_zip)
            .current_dir(&archive_source)
            .args(["a", "-t7z", "-y"])
            .arg(&archive)
            .arg("*")
            .status()
            .unwrap();
        assert!(status.success(), "create synthetic pinned runtime archive");
        let archive_bytes = fs::read(&archive).unwrap();
        let runtime = SpecialRuntime {
            stable_id: "user:13.1.1".to_owned(),
            version: "13.1.1".to_owned(),
            label: "Synthetic 32-Bitstrapper".to_owned(),
            executable_name: "Warframe.exe".to_owned(),
            bootstrapper_dll: Some("version.dll".to_owned()),
            archive: Some(SpecialRuntimeArchive {
                url: THIRTY_TWO_BITSTRAPPER_URL.to_owned(),
                size_bytes: archive_bytes.len() as u64,
                sha256: hash_bytes(&archive_bytes),
                cache_file: r"fixes\32bit-synthetic.7z".to_owned(),
                extract_directory: r"fixes\32bit-synthetic".to_owned(),
            }),
            files: vec![
                SpecialRuntimeFile {
                    name: "32-bitstrapper.asi".to_owned(),
                    size_bytes: asi_bytes.len() as u64,
                    sha256: hash_bytes(asi_bytes),
                },
                SpecialRuntimeFile {
                    name: "version.dll".to_owned(),
                    size_bytes: dll_bytes.len() as u64,
                    sha256: hash_bytes(dll_bytes),
                },
            ],
            launch_arguments: Vec::new(),
            server_fallback_build_label: None,
            optional_english_patch: None,
        };
        let policy = UserInstallPolicy {
            schema_version: USER_INSTALL_FIXES_SCHEMA_VERSION,
            special_runtimes: vec![runtime],
            unsupported: Vec::new(),
        };
        let seven_tool = ImportToolInput {
            source: seven_zip.clone(),
            expected_sha256: crate::runtime_provision::sha256_file(&seven_zip).unwrap(),
            expected_size: None,
        };
        let context = UserImportContext {
            policy: &policy,
            bootstrapper: None,
            sideloadify: None,
            seven_zip: Some(seven_tool),
            hotfix: None,
        };
        let entry = seed_entry("user:13.1.1");
        let receipt = execute_user_install_import(
            &root,
            &entry,
            &source,
            "user-import-13.1.1",
            &context,
            &crate::install_service::NoopInstallObserver,
            &NoSideloadRunner,
        )
        .expect("synthetic 13.1.1 import");
        assert_eq!(receipt.executable_name, "Warframe.exe");
        assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("version.dll"));
        let final_directory = root.join("Games/13.1.1");
        assert!(final_directory.join("Warframe.exe").is_file());
        assert_eq!(
            fs::read(final_directory.join("Warframe.exe")).unwrap(),
            b"synthetic game executable payload"
        );
        assert_eq!(
            fs::read(final_directory.join("32-bitstrapper.asi")).unwrap(),
            asi_bytes
        );
        assert_eq!(
            fs::read(final_directory.join("version.dll")).unwrap(),
            dll_bytes
        );
        let manifest = crate::installed_manifest::load_manifest(&final_directory).unwrap();
        assert_eq!(manifest.executable_name, "Warframe.exe");
        assert_eq!(manifest.bootstrapper_dll.as_deref(), Some("version.dll"));
        assert_eq!(manifest.supported_languages, vec!["zh"]);
        assert_eq!(manifest.supported_graphics_drivers, vec!["dx11", "dx9"]);
        assert_eq!(manifest.install_kind, INSTALL_KIND_USER_IMPORT);
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
        assert!(!root.join("Launcher/work/installs").exists());
        assert_eq!(
            crate::user_install_import::verified_special_runtime_files(
                &root,
                &policy.special_runtimes[0]
            )
            .unwrap()
            .len(),
            2
        );
        let launch = crate::launch_service::prepare_game_launch(
            &final_directory,
            &root.join("profile"),
            18123,
            18443,
        )
        .expect("32-bit launch preflight");
        assert_eq!(launch.executable_name, "Warframe.exe");
        assert_eq!(
            launch.arguments,
            vec![
                "-owfServerHost:127.0.0.1".to_owned(),
                "-owfHttpPort:18123".to_owned(),
            ]
        );
        let state = crate::bootstrapper_updates::load_state(&root).unwrap();
        assert!(
            crate::bootstrapper_updates::sync_bootstrapper_to_instance(
                &root,
                &final_directory,
                &state,
            )
            .unwrap()
            .is_empty(),
            "modern Bootstrapper sync must not overwrite 32-Bitstrapper"
        );
        assert_eq!(
            fs::read(final_directory.join("version.dll")).unwrap(),
            dll_bytes
        );

        fs::remove_file(final_directory.join("version.dll")).unwrap();
        fs::write(final_directory.join("32-bitstrapper.asi"), b"tampered").unwrap();
        let repair =
            crate::quick_repair::quick_repair_in_root_with_policy(&root, "13.1.1", &policy)
                .expect("Quick Repair handles 32-Bitstrapper");
        assert_eq!(
            repair
                .actions
                .iter()
                .filter(|item| item.component == "legacy_runtime" && item.action == "restored")
                .count(),
            2,
            "{:?}",
            repair.actions
        );
        assert_eq!(
            fs::read(final_directory.join("32-bitstrapper.asi")).unwrap(),
            asi_bytes
        );
        assert_eq!(
            fs::read(final_directory.join("version.dll")).unwrap(),
            dll_bytes
        );
        assert_eq!(
            crate::installed_manifest::verify_installed(&final_directory, true).status,
            "ok"
        );
    }

    #[test]
    fn synthetic_beta2_user_imports_need_no_dll_hotfix_or_sideload_and_use_legacy_launch_args() {
        for (id, version, _instance_id, fallback) in [
            ("user:5.1.0", "5.1.0", "user-5.1.0", "2012.12.31.16.20/"),
            ("user:5.2.0", "5.2.0", "user-5.2.0", "2013.01.04.10.41/"),
        ] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("launcher");
            fs::create_dir_all(&root).unwrap();
            let source = temp.path().join(format!("download-{version}"));
            write_synthetic_game(&source, "Warframe.exe", false);
            let before_source = snapshot_tree(&source);
            let context = UserImportContext {
                policy: policy().unwrap(),
                bootstrapper: None,
                sideloadify: None,
                seven_zip: None,
                hotfix: None,
            };
            let entry = seed_entry(id);
            let operation_id = format!("beta2-{version}");
            let receipt = execute_user_install_import(
                &root,
                &entry,
                &source,
                &operation_id,
                &context,
                &crate::install_service::NoopInstallObserver,
                &NoSideloadRunner,
            )
            .expect("verified Beta 2 folder imports without tools");
            assert_eq!(receipt.executable_name, "Warframe.exe");
            assert_eq!(receipt.bootstrapper_dll, None);
            assert_eq!(before_source, snapshot_tree(&source));
            let final_directory = receipt.instance_directory.clone();
            assert_eq!(final_directory, root.join("Games").join(version));
            assert!(final_directory.join("Warframe.exe").is_file());
            for forbidden in [
                "wtsapi32.dll",
                "dwmapi.dll",
                "version.dll",
                "OpenWF/Hotfix.owf",
            ] {
                assert!(
                    !final_directory.join(forbidden).exists(),
                    "{id} must not deploy {forbidden}"
                );
            }
            let manifest = crate::installed_manifest::load_manifest(&final_directory).unwrap();
            assert_eq!(manifest.executable_name, "Warframe.exe");
            assert_eq!(manifest.bootstrapper_dll, None);
            assert!(!manifest.sideload_required);
            assert_eq!(
                crate::installed_manifest::verify_installed(&final_directory, true).status,
                "ok"
            );
            assert_eq!(
                crate::user_install_import::server_fallback_build_label(id, version).unwrap(),
                Some(fallback.to_owned())
            );
            let launch = crate::launch_service::prepare_game_launch(
                &final_directory,
                &root.join("profile"),
                18123,
                18443,
            )
            .expect("Beta 2 launch preflight");
            assert_eq!(launch.executable_name, "Warframe.exe");
            assert_eq!(
                launch.arguments,
                vec![
                    "-webserver:http://127.0.0.1:18123/api/".to_owned(),
                    "-language:ru".to_owned(),
                    "-fullscreen:0".to_owned(),
                ]
            );
            let client_config_path = final_directory.join("OpenWF/Client Config.json");
            let mut client_config: serde_json::Value =
                serde_json::from_slice(&fs::read(&client_config_path).unwrap()).unwrap();
            client_config["fallback_language"] = serde_json::json!("en");
            client_config["fallback_windowMode"] = serde_json::json!(1);
            fs::write(
                &client_config_path,
                serde_json::to_vec_pretty(&client_config).unwrap(),
            )
            .unwrap();
            let configured = crate::launch_service::prepare_game_launch(
                &final_directory,
                &root.join("profile"),
                18123,
                18443,
            )
            .expect("Beta 2 launch preflight with explicit client settings");
            assert_eq!(
                configured.arguments,
                vec![
                    "-webserver:http://127.0.0.1:18123/api/".to_owned(),
                    "-language:en".to_owned(),
                    "-fullscreen:1".to_owned(),
                ]
            );
            let state = crate::bootstrapper_updates::load_state(&root).unwrap();
            assert!(
                crate::bootstrapper_updates::sync_bootstrapper_to_instance(
                    &root,
                    &final_directory,
                    &state,
                )
                .unwrap()
                .is_empty(),
                "64-bit Bootstrapper sync must skip Beta 2"
            );
            assert!(!final_directory.join("wtsapi32.dll").exists());
            assert!(!root.join("Launcher/work/installs").exists());
            let repair = crate::quick_repair::quick_repair_in_root_with_policy(
                &root,
                version,
                policy().unwrap(),
            )
            .expect("Beta 2 Quick Repair succeeds without a Bootstrapper or Hotfix");
            assert!(
                repair.actions.iter().all(|action| {
                    action.component != "legacy_runtime" && action.component != "bootstrapper"
                }),
                "Beta 2 Quick Repair must not deploy or check 64-bit Bootstrapper files"
            );
            assert!(!final_directory.join("wtsapi32.dll").exists());
            assert!(!final_directory.join("OpenWF/Hotfix.owf").exists());
        }
    }

    #[test]
    fn cancelling_a_job_during_copy_cleans_work_and_leaves_source_and_instances_untouched() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        fs::create_dir_all(&root).unwrap();
        let source = temp.path().join("download-cancel");
        write_synthetic_game(&source, "Warframe.x64.exe", true);
        let before_source = snapshot_tree(&source);
        let boot_bytes = b"synthetic verified Bootstrapper bytes";
        let boot = write_tool(
            &root.join("OpenWF-Core/Bootstrapper/dwmapi.dll"),
            boot_bytes,
        );
        let context = UserImportContext {
            policy: policy().unwrap(),
            bootstrapper: Some(boot),
            sideloadify: None,
            seven_zip: None,
            hotfix: None,
        };
        let jobs = JobManager::new();
        let handle = jobs.create_user_import("19.5.3", "user:19.5.3");
        assert!(
            !handle.view().can_pause,
            "import is cancellable but not resumable"
        );
        let observer = CancelAfterObserver {
            handle: handle.clone(),
            threshold: 128 * 1024,
        };
        let entry = seed_entry("user:19.5.3");
        let error = execute_user_install_import(
            &root,
            &entry,
            &source,
            "user-import-cancelled",
            &context,
            &observer,
            &NoSideloadRunner,
        )
        .expect_err("cooperative cancellation stops the import");
        assert_eq!(error.code, "user_import_cancelled");
        assert!(handle.is_cancelled());
        assert!(
            !root.join("Launcher/work/installs").exists(),
            "work directory must be removed"
        );
        assert!(
            !root.join("Games").exists(),
            "cancelled import must never create an instance or leave instances behind"
        );
        assert!(!root.join("Games/user-19.5.3").exists());
        assert_eq!(before_source, snapshot_tree(&source));
        handle.finish_interrupted();
        let view = handle.view();
        assert_eq!(view.kind, "userImport");
        assert_eq!(view.status, "cancelled");
        assert!(
            view.message
                .contains("original download folder was not changed")
        );
        assert!(!jobs.has_active());
    }

    fn optional_patch_json_mut(json: &mut serde_json::Value) -> &mut serde_json::Value {
        json["specialRuntimes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|runtime| runtime["stableId"] == "user:5.1.0")
            .unwrap()
            .get_mut("optionalEnglishPatch")
            .unwrap()
    }

    #[test]
    fn embedded_optional_english_patch_pin_and_guards_are_validated() {
        let embedded = policy().unwrap();
        let patch = embedded
            .optional_english_patch_for("user:5.1.0", "5.1.0")
            .unwrap()
            .expect("5.1.0 has a pinned optional English patch");
        assert_eq!(patch.id, ENGLISH_PATCH_51_ID);
        assert_eq!(patch.label, "5.1.0 English patch");
        assert_eq!(patch.url, ENGLISH_PATCH_51_URL);
        assert_eq!(patch.size_bytes, ENGLISH_PATCH_51_SIZE);
        assert_eq!(patch.sha256, ENGLISH_PATCH_51_SHA256);
        assert_eq!(patch.cache_file, ENGLISH_PATCH_51_CACHE_FILE);
        assert_eq!(patch.layout.destination, "Cache.Windows");
        assert_eq!(
            patch
                .layout
                .files
                .iter()
                .map(|file| {
                    (
                        file.path.as_str(),
                        file.size_bytes,
                        file.sha256.as_str(),
                        file.deploy,
                    )
                })
                .collect::<Vec<_>>(),
            ENGLISH_PATCH_51_FILES.to_vec()
        );
        assert!(
            embedded
                .optional_english_patch_for("user:5.2.0", "5.2.0")
                .unwrap()
                .is_none()
        );
        assert!(
            embedded
                .optional_english_patch_for("user:5.1.0", "5.2.0")
                .is_err()
        );

        assert_eq!(
            ensure_optional_patch_allowed(true, false)
                .expect_err("active job blocks the patch")
                .code,
            "optional_patch_jobs_active"
        );
        assert_eq!(
            ensure_optional_patch_allowed(false, true)
                .expect_err("active session blocks the patch")
                .code,
            "optional_patch_session_active"
        );
        assert!(ensure_optional_patch_allowed(false, false).is_ok());

        let base: serde_json::Value = serde_json::from_str(USER_INSTALL_FIXES_JSON).unwrap();
        let mut invalid_cases: Vec<(&str, serde_json::Value)> = Vec::new();

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["id"] = serde_json::json!("../wrong-patch-id");
        invalid_cases.push(("invalid ID", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["url"] = serde_json::json!(
            "https://example.invalid/supplementals/5.1.0%20hacky%20english%20patch.7z"
        );
        invalid_cases.push(("different URL", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["sizeBytes"] = serde_json::json!(264_704);
        invalid_cases.push(("wrong archive size", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["sha256"] = serde_json::json!("0".repeat(64));
        invalid_cases.push(("wrong archive digest", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["cacheFile"] = serde_json::json!(r"..\outside.7z");
        invalid_cases.push(("unsafe cache path", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["destination"] =
            serde_json::json!("nestedSubfolder");
        invalid_cases.push(("nested extraction destination", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["destination"] = serde_json::json!("gameRoot");
        invalid_cases.push(("wrong pinned extraction destination", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][0]["deploy"] =
            serde_json::json!(false);
        invalid_cases.push(("payload marked readme-only", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][2]["deploy"] =
            serde_json::json!(true);
        invalid_cases.push(("readme marked deployable", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][0]["path"] =
            serde_json::json!("../H.Misc_ru.cache");
        invalid_cases.push(("unsafe extracted member path", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][1]["path"] =
            serde_json::json!("H.Misc_ru.cache");
        invalid_cases.push(("duplicate extracted member", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][0]["sizeBytes"] =
            serde_json::json!(0);
        invalid_cases.push(("zero-sized extracted member", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"][0]["sha256"] =
            serde_json::json!("not-a-sha256");
        invalid_cases.push(("invalid extracted member digest", case));

        let mut case = base.clone();
        optional_patch_json_mut(&mut case)["layout"]["files"]
            .as_array_mut()
            .unwrap()
            .pop();
        invalid_cases.push(("missing extracted member", case));

        for (label, invalid) in invalid_cases {
            assert!(
                UserInstallPolicy::from_json(&invalid.to_string()).is_err(),
                "{label} must be rejected"
            );
        }
    }

    #[test]
    fn optional_patch_cache_destination_is_case_insensitive_and_refuses_missing_or_linked_directory()
     {
        let temp = tempdir().unwrap();
        let instance = temp.path().join("instance");
        let cache = instance.join("Cache.Windows");
        fs::create_dir_all(&cache).unwrap();
        assert_eq!(
            resolve_optional_patch_destination(&instance, "gameRoot").unwrap(),
            instance
        );
        assert_eq!(
            resolve_optional_patch_destination(&instance, "Cache.Windows").unwrap(),
            cache
        );
        let differently_cased = instance.join("cache.windows");
        fs::rename(&cache, &differently_cased).unwrap();
        assert_eq!(
            resolve_optional_patch_destination(&instance, "Cache.Windows").unwrap(),
            differently_cased
        );
        fs::rename(&differently_cased, &cache).unwrap();
        fs::remove_dir(&cache).unwrap();
        assert_eq!(
            resolve_optional_patch_destination(&instance, "Cache.Windows")
                .expect_err("missing Cache.Windows must fail")
                .code,
            "optional_patch_cache_directory_missing"
        );

        let outside = temp.path().join("outside-cache");
        fs::create_dir(&outside).unwrap();
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&cache)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "create Cache.Windows junction fixture");
        let linked = resolve_optional_patch_destination(&instance, "Cache.Windows")
            .expect_err("a linked Cache.Windows must fail closed");
        assert_eq!(linked.code, "optional_patch_unsafe_path");
        assert!(linked.message.contains("link or reparse point"));
        fs::remove_dir(&cache).unwrap();
        assert!(outside.is_dir(), "removing the junction keeps its target");
    }

    #[test]
    fn optional_english_patch_overlays_verifies_updates_manifest_and_is_idempotent() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        let instance = root.join("Games/user-5.1.0");
        fs::create_dir_all(instance.join("Cache.Windows")).unwrap();
        fs::create_dir_all(instance.join("payload")).unwrap();
        fs::write(
            instance.join("Warframe.exe"),
            b"synthetic Beta 2 executable",
        )
        .unwrap();
        fs::write(
            instance.join("Cache.Windows/H.Misc_ru.cache"),
            b"original Russian cache",
        )
        .unwrap();
        fs::write(
            instance.join("Cache.Windows/H.Misc_ru.toc"),
            b"original Russian toc",
        )
        .unwrap();
        fs::write(
            instance.join("payload/untouched.bin"),
            b"unrelated immutable asset",
        )
        .unwrap();
        let languages = vec!["ru".to_owned()];
        let graphics = vec!["dx9".to_owned(), "dx11".to_owned()];
        let metadata = crate::installed_manifest::ManifestWriteMetadata {
            executable_name: "Warframe.exe",
            supported_languages: &languages,
            supported_graphics_drivers: &graphics,
            install_kind: INSTALL_KIND_USER_IMPORT,
            sideload_required: None,
        };
        crate::installed_manifest::write_staged_manifest_with_metadata(
            &instance,
            "user:5.1.0",
            "5.1.0",
            None,
            "optional-patch-fixture",
            "",
            &[],
            &metadata,
            None,
        )
        .unwrap();
        assert_eq!(verify_installed(&instance, true).status, "ok");

        let seven_zip = crate::legacy_fixes::test_seven_zip();
        let archive_source = temp.path().join("synthetic-english-patch-source");
        fs::create_dir_all(&archive_source).unwrap();
        let patch_files: [(&str, &[u8], bool); 3] = [
            ("H.Misc_ru.cache", b"synthetic English cache payload", true),
            ("H.Misc_ru.toc", b"synthetic English toc payload", true),
            ("README.txt", b"synthetic patch readme", false),
        ];
        for (name, bytes, _) in patch_files {
            fs::write(archive_source.join(name), bytes).unwrap();
        }
        let archive = temp.path().join("synthetic-english-patch.7z");
        let status = Command::new(&seven_zip)
            .current_dir(&archive_source)
            .args(["a", "-t7z", "-y"])
            .arg(&archive)
            .arg("*")
            .status()
            .unwrap();
        assert!(status.success(), "create synthetic optional patch archive");
        let archive_bytes = fs::read(&archive).unwrap();
        let patch = OptionalEnglishPatch {
            id: ENGLISH_PATCH_51_ID.to_owned(),
            label: ENGLISH_PATCH_51_LABEL.to_owned(),
            url: ENGLISH_PATCH_51_URL.to_owned(),
            size_bytes: archive_bytes.len() as u64,
            sha256: hash_bytes(&archive_bytes),
            cache_file: ENGLISH_PATCH_51_CACHE_FILE.to_owned(),
            layout: OptionalEnglishPatchLayout {
                destination: ENGLISH_PATCH_51_DESTINATION.to_owned(),
                files: patch_files
                    .iter()
                    .map(|(name, bytes, deploy)| OptionalEnglishPatchFile {
                        path: (*name).to_owned(),
                        size_bytes: bytes.len() as u64,
                        sha256: hash_bytes(bytes),
                        deploy: *deploy,
                    })
                    .collect(),
            },
        };
        let mut synthetic_policy = policy().unwrap().clone();
        synthetic_policy
            .special_runtimes
            .iter_mut()
            .find(|runtime| runtime.stable_id == "user:5.1.0")
            .unwrap()
            .optional_english_patch = Some(patch.clone());

        let first = apply_optional_build_patch_in_root(
            &root,
            "user-5.1.0",
            &synthetic_policy,
            &archive,
            &seven_zip,
            "optional-patch-apply-test",
        )
        .expect("verified optional patch applies to the installed instance");
        assert!(!first.already_applied);
        assert_eq!(first.patch_id, patch.id);
        assert_eq!(first.sha256, patch.sha256);
        assert_eq!(
            first.updated_files,
            vec![
                "Cache.Windows/H.Misc_ru.cache",
                "Cache.Windows/H.Misc_ru.toc"
            ]
        );
        for (name, bytes, deploy) in patch_files {
            if deploy {
                assert_eq!(
                    fs::read(instance.join("Cache.Windows").join(name)).unwrap(),
                    bytes,
                    "{name}"
                );
                assert!(
                    !instance.join(name).exists(),
                    "{name} must not be written beside Warframe.exe"
                );
            } else {
                assert!(!instance.join(name).exists(), "{name} stays scratch-only");
                assert!(
                    !instance.join("Cache.Windows").join(name).exists(),
                    "{name} must not be copied into Cache.Windows"
                );
            }
        }
        assert_eq!(
            fs::read(instance.join("payload/untouched.bin")).unwrap(),
            b"unrelated immutable asset"
        );
        let manifest = load_manifest(&instance).unwrap();
        assert!(manifest.has_applied_optional_patch(&patch.id, &patch.sha256));
        assert_eq!(manifest.applied_optional_patches.len(), 1);
        for (name, bytes, deploy) in patch_files {
            if !deploy {
                assert!(
                    manifest.files.iter().all(|file| file.path != name),
                    "{name} is readme-only and must not enter the integrity manifest"
                );
                continue;
            }
            let manifest_path = format!("Cache.Windows/{name}");
            let recorded = manifest
                .files
                .iter()
                .find(|file| file.path == manifest_path)
                .unwrap_or_else(|| panic!("{manifest_path} must be recorded"));
            assert_eq!(recorded.size, bytes.len() as u64);
            assert_eq!(recorded.sha256, hash_bytes(bytes));
            assert!(
                manifest.files.iter().all(|file| file.path != name),
                "no stale root record may remain for {name}"
            );
        }
        assert_eq!(verify_installed(&instance, false).status, "ok");
        assert_eq!(verify_installed(&instance, true).status, "ok");
        assert!(
            !root.join("Launcher/work/installs").exists(),
            "work scratch must be cleaned"
        );

        let missing_archive = temp.path().join("archive-not-needed-when-applied.7z");
        let second = apply_optional_build_patch_in_root(
            &root,
            "user-5.1.0",
            &synthetic_policy,
            &missing_archive,
            &seven_zip,
            "optional-patch-idempotent-test",
        )
        .expect("an already-applied patch skips archive work");
        assert!(second.already_applied);
        assert!(second.updated_files.is_empty());
        assert_eq!(second.sha256, patch.sha256);
        assert_eq!(load_manifest(&instance).unwrap(), manifest);
        assert_eq!(verify_installed(&instance, true).status, "ok");
        assert!(
            !root.join("Launcher/work/installs").exists(),
            "idempotent retry leaves no scratch"
        );
    }

    #[test]
    fn user_import_uses_the_dynamic_cached_bootstrapper_for_all_size_changes() {
        let toolchain = crate::toolchain::load_toolchain_policy().unwrap();
        let pinned_size = toolchain.bootstrapper.size_bytes as usize;
        for (label, size) in [
            ("larger", pinned_size + 223),
            ("same", pinned_size),
            ("smaller", pinned_size.saturating_sub(223).max(1)),
        ] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("launcher");
            fs::create_dir_all(&root).unwrap();
            let download = temp.path().join("download");
            let game = download.join("Warframe 19.5.3");
            write_synthetic_game(&game, "Warframe.x64.exe", false);
            let bytes: Vec<u8> = (0..size)
                .map(|index| ((index * 31 + size) % 251) as u8)
                .collect();
            let cached = root.join("OpenWF-Core/Bootstrapper/dwmapi.dll");
            fs::create_dir_all(cached.parent().unwrap()).unwrap();
            fs::write(&cached, &bytes).unwrap();
            let dynamic_sha = hash_bytes(&bytes);
            crate::bootstrapper_updates::save_state_for_test(
                &root,
                &crate::bootstrapper_updates::BootstrapperState {
                    schema_version: 1,
                    version: "0.14.3".to_owned(),
                    sha256: dynamic_sha.clone(),
                    hotfix: String::new(),
                    hotfix_sha256: String::new(),
                    updated_at: "2026-12-23T00:00:00Z".to_owned(),
                    last_check: None,
                },
            )
            .unwrap();
            let entry = seed_entry("user:19.5.3");
            let context = build_import_context(&root, &entry, policy().unwrap())
                .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            let bootstrapper = context
                .bootstrapper
                .as_ref()
                .unwrap_or_else(|| panic!("{label}: import context has no Bootstrapper"));
            assert_eq!(bootstrapper.source, cached, "{label}");
            assert_eq!(bootstrapper.expected_sha256, dynamic_sha, "{label}");
            assert_eq!(bootstrapper.expected_size, Some(size as u64), "{label}");
            let receipt = execute_user_install_import(
                &root,
                &entry,
                &download,
                "user-import-dynamic-bootstrapper",
                &context,
                &crate::install_service::NoopInstallObserver,
                &NoSideloadRunner,
            )
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
            assert_eq!(receipt.bootstrapper_dll.as_deref(), Some("wtsapi32.dll"));
            assert_eq!(
                fs::read(receipt.instance_directory.join("wtsapi32.dll")).unwrap(),
                bytes,
                "{label}"
            );
            assert_eq!(
                fs::read(&cached).unwrap(),
                bytes,
                "{label}: cached dwmapi.dll must stay intact"
            );
        }
    }
}
