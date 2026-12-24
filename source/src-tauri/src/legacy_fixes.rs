//! Explicit, data-driven compatibility fixes for historical Steam builds.
//!
//! Modern and future catalog rows never enter this module's policy table.
//! Only exact stable catalog IDs in the embedded, schema-versioned registry
//! receive a pinned supplemental archive, a Tools bundle requirement, a chat
//! requirement, or a non-default launch mode. This is deliberately a small
//! declarative exception list rather than version-comparison branches spread
//! through the generic installer.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use openwf_core::recipes::{BootstrapperDll, capabilities_for_game_version};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::State;

use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::session_service::{AppPaths, SessionCommandError, SessionManager};

const LEGACY_FIXES_JSON: &str = include_str!("../resources/legacy-fixes.json");
pub const LEGACY_FIXES_SCHEMA_VERSION: u32 = 1;
const TOOLS_DIRECTORY: &str = "Tools";
const TOOLS_CACHE_PREFIX: &str = r"fixes\tools-";
const TOOLS_MEGA_URL: &str =
    "https://mega.nz/file/1gAFzTaI#rjrzbZce6zTSprDzc92glCHVlXC55RoFzAcsKeR8VFM";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LegacyFixRegistry {
    schema_version: u32,
    fixes: Vec<LegacyFixDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LegacyFixDeclaration {
    stable_id: String,
    version: String,
    #[serde(default)]
    supplemental_archives: Vec<SupplementalArchive>,
    #[serde(default)]
    requires_tools_bundle: Option<ToolsBundleRequirement>,
    #[serde(default)]
    requires_chat_server: bool,
    #[serde(default)]
    launch_mode: Option<LegacyLaunchMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SupplementalArchive {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
    pub(crate) cache_file: String,
    pub(crate) destination: String,
    #[serde(default)]
    pub(crate) replaces_executable_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ToolsBundleRequirement {
    id: String,
    label: String,
    mega_url: String,
    upstream_cli_archive_name: String,
    upstream_cli_sha1: String,
    cache_directory: String,
    destination: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum LaunchModeKind {
    Webserver,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyLaunchMode {
    id: String,
    kind: LaunchModeKind,
    label: String,
    bootstrapper_dll: Option<BootstrapperDll>,
    arguments: Vec<String>,
}

/// One file-affecting fix recorded in the installed integrity manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppliedLegacyFix {
    pub id: String,
    /// SHA-256 of the pinned archive, or of the normalized manual Tools tree.
    pub sha256: String,
}

/// A cached fix input recorded by a prepared install plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlannedLegacyFix {
    pub id: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub destination: String,
}

/// Resolved, trusted install-job inputs. Paths come only from a validated plan.
#[derive(Debug, Clone)]
pub struct CachedLegacyFix {
    pub id: String,
    pub sha256: String,
    pub archive: Option<PathBuf>,
    pub directory: Option<PathBuf>,
    pub size_bytes: Option<u64>,
    pub destination: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsBundleReceipt {
    pub id: String,
    pub label: String,
    pub cache_directory: String,
    pub tree_sha256: String,
    pub files: usize,
    pub bytes: u64,
}

/// Structured metadata consumed by readiness and the Versions UI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LegacyFixStatus {
    pub summary: Option<String>,
    pub has_built_in_fix: bool,
    pub requires_chat_server: bool,
    pub requires_tools_bundle: bool,
    pub tools_bundle_ready: bool,
}

static EMBEDDED_POLICY: OnceLock<Result<LegacyFixRegistry, String>> = OnceLock::new();

/// Load the validated embedded registry. Invalid policy fails closed.
pub(crate) fn policy() -> Result<&'static LegacyFixRegistry, String> {
    match EMBEDDED_POLICY.get_or_init(|| LegacyFixRegistry::from_json(LEGACY_FIXES_JSON)) {
        Ok(registry) => Ok(registry),
        Err(error) => Err(error.clone()),
    }
}

impl LegacyFixRegistry {
    fn from_json(json: &str) -> Result<Self, String> {
        let registry: Self = serde_json::from_str(json)
            .map_err(|error| format!("legacy-fixes.json is invalid: {error}"))?;
        registry.validate()?;
        Ok(registry)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != LEGACY_FIXES_SCHEMA_VERSION {
            return Err(format!(
                "unsupported legacy-fixes schema {}",
                self.schema_version
            ));
        }
        let mut stable_ids = HashSet::new();
        let mut cache_files = HashSet::new();
        let mut tools: HashMap<&str, &ToolsBundleRequirement> = HashMap::new();
        for declaration in &self.fixes {
            validate_stable_id(&declaration.stable_id)?;
            validate_version(&declaration.version)?;
            if !stable_ids.insert(declaration.stable_id.as_str()) {
                return Err(format!(
                    "legacy-fixes.json repeats stable ID {}",
                    declaration.stable_id
                ));
            }
            let has_file_fixes = !declaration.supplemental_archives.is_empty()
                || declaration.requires_tools_bundle.is_some();
            if !has_file_fixes
                && !declaration.requires_chat_server
                && declaration.launch_mode.is_none()
            {
                return Err(format!(
                    "{} declares no legacy fix or requirement",
                    declaration.stable_id
                ));
            }
            let mut replacing_archives = 0;
            for archive in &declaration.supplemental_archives {
                validate_identifier("supplemental archive ID", &archive.id)?;
                if archive.label.trim().is_empty() {
                    return Err(format!("{} has an empty archive label", archive.id));
                }
                validate_pinned_https_url(&archive.id, &archive.url)?;
                if archive.size_bytes == 0 {
                    return Err(format!("{} has a zero pinned byte size", archive.id));
                }
                validate_sha256(&format!("{} SHA-256", archive.id), &archive.sha256)?;
                if !archive
                    .sha256
                    .bytes()
                    .all(|byte| !byte.is_ascii_uppercase())
                {
                    return Err(format!("{} SHA-256 must be lowercase", archive.id));
                }
                if !archive.cache_file.starts_with(r"fixes\") {
                    return Err(format!(
                        "{} must be cached below Launcher\\cache\\fixes",
                        archive.id
                    ));
                }
                if !crate::toolchain::is_safe_relative_path(&archive.cache_file)
                    || archive
                        .cache_file
                        .split(['\\', '/'])
                        .any(|part| part == "..")
                {
                    return Err(format!("{} cache path is unsafe", archive.id));
                }
                if !cache_files.insert(archive.cache_file.to_ascii_lowercase()) {
                    return Err(format!("{} reuses a cached fix path", archive.id));
                }
                validate_destination(&archive.id, &archive.destination)?;
                if !archive.cache_file.to_ascii_lowercase().ends_with(".7z") {
                    return Err(format!("{} must be a .7z supplemental", archive.id));
                }
                if let Some(digest) = &archive.replaces_executable_sha256 {
                    validate_sha256(&format!("{} executable SHA-256", archive.id), digest)?;
                    replacing_archives += 1;
                    let capabilities = capabilities_for_game_version(&declaration.version);
                    if capabilities.sideload_required != Some(false) {
                        return Err(format!(
                            "{} overrides an executable for a target with an unhandled Sideloadify transform",
                            archive.id
                        ));
                    }
                }
            }
            if replacing_archives > 1 {
                return Err(format!(
                    "{} has more than one executable-overriding archive",
                    declaration.stable_id
                ));
            }
            if let Some(requirement) = &declaration.requires_tools_bundle {
                validate_tools_requirement(requirement)?;
                if let Some(existing) = tools.insert(requirement.id.as_str(), requirement)
                    && *existing != *requirement
                {
                    return Err(format!(
                        "Tools bundle {} has conflicting declarations",
                        requirement.id
                    ));
                }
            }
            if let Some(mode) = &declaration.launch_mode {
                validate_launch_mode(mode)?;
            }
        }
        Ok(())
    }

    fn declaration(&self, stable_id: &str) -> Option<&LegacyFixDeclaration> {
        self.fixes
            .iter()
            .find(|declaration| declaration.stable_id == stable_id)
    }

    fn declaration_for_version(
        &self,
        stable_id: &str,
        version: &str,
    ) -> Result<Option<&LegacyFixDeclaration>, String> {
        let Some(declaration) = self.declaration(stable_id) else {
            return Ok(None);
        };
        if declaration.version != version {
            return Err(format!(
                "legacy fix {} targets {}, but the catalog row is {version}",
                declaration.stable_id, declaration.version
            ));
        }
        Ok(Some(declaration))
    }

    fn summary(&self, declaration: &LegacyFixDeclaration, tools_ready: bool) -> Option<String> {
        let mut parts = Vec::new();
        for archive in &declaration.supplemental_archives {
            parts.push(format!("Includes {}", archive.label));
        }
        if let Some(requirement) = &declaration.requires_tools_bundle {
            if tools_ready {
                parts.push(format!("Applies the {}", requirement.label));
            } else {
                parts.push(format!(
                    "Downloads and applies the {} automatically",
                    requirement.label
                ));
            }
        }
        if let Some(mode) = &declaration.launch_mode {
            parts.push(mode.label.clone());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }
}

fn validate_stable_id(value: &str) -> Result<(), String> {
    let Some(id) = value.strip_prefix("steam:") else {
        return Err(format!("legacy fix stable ID must be a Steam row: {value}"));
    };
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("legacy fix stable ID is invalid: {value}"));
    }
    Ok(())
}

fn validate_version(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('.')
        || value.ends_with('.')
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return Err(format!("legacy fix version is invalid: {value:?}"));
    }
    Ok(())
}

fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 96
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        || value == "."
        || value == ".."
    {
        return Err(format!("{label} is invalid: {value:?}"));
    }
    Ok(())
}

fn validate_sha256(label: &str, value: &str) -> Result<(), String> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{label} must be a 64-character SHA-256"));
    }
    Ok(())
}

fn validate_pinned_https_url(label: &str, value: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value).map_err(|error| format!("{label} URL: {error}"))?;
    if url.scheme() != "https"
        || url.host_str() != Some("about.openwf.io")
        || !url.path().starts_with("/supplementals/")
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(format!(
            "{label} must be a pinned HTTPS archive on about.openwf.io/supplementals"
        ));
    }
    if !url.path().to_ascii_lowercase().ends_with(".7z") {
        return Err(format!("{label} URL must name a .7z archive"));
    }
    Ok(())
}

fn validate_destination(label: &str, value: &str) -> Result<(), String> {
    if value == "." {
        return Ok(());
    }
    if !crate::toolchain::is_safe_relative_path(value) || Path::new(value).is_absolute() {
        return Err(format!(
            "{label} destination must be '.' or a safe relative directory"
        ));
    }
    Ok(())
}

fn validate_tools_requirement(requirement: &ToolsBundleRequirement) -> Result<(), String> {
    validate_identifier("Tools bundle ID", &requirement.id)?;
    if requirement.label.trim().is_empty() {
        return Err("Tools bundle label is empty".to_owned());
    }
    if requirement.mega_url != TOOLS_MEGA_URL {
        return Err("Tools bundle must record the verified upstream Mega link".to_owned());
    }
    let url = reqwest::Url::parse(&requirement.mega_url)
        .map_err(|error| format!("Tools bundle Mega URL: {error}"))?;
    if url.scheme() != "https"
        || url.host_str() != Some("mega.nz")
        || !url.path().starts_with("/file/")
        || url.fragment().is_none_or(str::is_empty)
    {
        return Err("Tools bundle Mega URL is not a pinned file link".to_owned());
    }
    if requirement.upstream_cli_archive_name.is_empty()
        || !requirement
            .upstream_cli_archive_name
            .to_ascii_lowercase()
            .ends_with(".7z")
        || requirement
            .upstream_cli_archive_name
            .chars()
            .any(|character| matches!(character, '/' | '\\' | '\0'))
    {
        return Err("Tools bundle upstream archive name is invalid".to_owned());
    }
    if requirement.upstream_cli_sha1.len() != 40
        || !requirement
            .upstream_cli_sha1
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || requirement
            .upstream_cli_sha1
            .bytes()
            .any(|byte| byte.is_ascii_uppercase())
    {
        return Err("Tools bundle upstream CLI SHA-1 must be 40 lowercase hex digits".to_owned());
    }
    if !requirement.cache_directory.starts_with(TOOLS_CACHE_PREFIX)
        || !crate::toolchain::is_safe_relative_path(&requirement.cache_directory)
        || Path::new(&requirement.cache_directory).is_absolute()
    {
        return Err(
            "Tools bundle cache directory must stay below Launcher\\cache\\fixes\\tools-..."
                .to_owned(),
        );
    }
    validate_destination("Tools bundle", &requirement.destination)?;
    Ok(())
}

fn validate_launch_mode(mode: &LegacyLaunchMode) -> Result<(), String> {
    validate_identifier("launch mode ID", &mode.id)?;
    if mode.label.trim().is_empty() || mode.arguments.is_empty() {
        return Err("legacy launch mode needs a label and arguments".to_owned());
    }
    if mode.kind != LaunchModeKind::Webserver {
        return Err("unsupported legacy launch mode".to_owned());
    }
    for argument in &mode.arguments {
        if argument.trim().is_empty()
            || !argument.contains("{httpPort}")
            || argument.replace("{httpPort}", "").contains(['{', '}'])
        {
            return Err(
                "legacy launch arguments may use only the {httpPort} placeholder".to_owned(),
            );
        }
    }
    Ok(())
}

/// Fail closed if a catalog row's version does not match its explicit fix entry.
pub fn validate_catalog_version(stable_id: &str, version: &str) -> Result<(), String> {
    policy()?.declaration_for_version(stable_id, version)?;
    Ok(())
}

/// Expected Bootstrapper for this exact target, optionally overridden to none.
pub fn required_bootstrapper_dll(stable_id: &str, version: &str) -> Result<Option<String>, String> {
    let registry = policy()?;
    if let Some(declaration) = registry.declaration_for_version(stable_id, version)?
        && let Some(mode) = &declaration.launch_mode
    {
        return Ok(mode.bootstrapper_dll.map(|dll| dll.file_name().to_owned()));
    }
    capabilities_for_game_version(version)
        .bootstrapper_dll
        .map(|dll| Some(dll.file_name().to_owned()))
        .ok_or_else(|| "the version label does not determine a Bootstrapper filename".to_owned())
}

/// True only when the registry explicitly installs this row without a DLL.
pub fn bootstrapper_not_required(stable_id: &str, version: &str) -> Result<bool, String> {
    Ok(required_bootstrapper_dll(stable_id, version)?.is_none())
}

/// Inspect the canonical Tools bundle once for a whole readiness report.
pub(crate) fn tools_bundle_ready_for_root(root: Option<&Path>) -> bool {
    let Ok(requirement) = tools_bundle_policy() else {
        return false;
    };
    root.is_some_and(|root| tools_bundle_ready(root, requirement))
}

/// Evaluate fix metadata for readiness without downloading anything, using
/// the Tools-bundle inspection already shared by the report.
pub(crate) fn status_for_with_tools_ready(
    stable_id: &str,
    version: &str,
    available_tools_bundle_ready: bool,
) -> Result<LegacyFixStatus, String> {
    let registry = policy()?;
    let Some(declaration) = registry.declaration_for_version(stable_id, version)? else {
        return Ok(LegacyFixStatus {
            summary: None,
            has_built_in_fix: false,
            requires_chat_server: false,
            requires_tools_bundle: false,
            tools_bundle_ready: false,
        });
    };
    let tools_bundle_ready =
        declaration.requires_tools_bundle.is_some() && available_tools_bundle_ready;
    Ok(LegacyFixStatus {
        summary: registry.summary(declaration, tools_bundle_ready),
        has_built_in_fix: !declaration.supplemental_archives.is_empty()
            || declaration.requires_tools_bundle.is_some()
            || declaration.launch_mode.is_some(),
        requires_chat_server: declaration.requires_chat_server,
        requires_tools_bundle: declaration.requires_tools_bundle.is_some(),
        tools_bundle_ready,
    })
}

/// Exact declaration lookup, including optional manual requirements.
pub(crate) fn declaration_for(
    stable_id: &str,
) -> Result<Option<&'static LegacyFixDeclaration>, String> {
    Ok(policy()?.declaration(stable_id))
}

pub fn requires_chat_server(stable_id: &str) -> Result<bool, String> {
    Ok(declaration_for(stable_id)?.is_some_and(|declaration| declaration.requires_chat_server))
}

/// Extra game arguments for the verified registry launch mode, if any.
pub fn game_arguments(stable_id: &str, http_port: u16) -> Result<Vec<String>, String> {
    game_arguments_for_host(stable_id, "127.0.0.1", http_port)
}

/// Extra game arguments for the verified registry launch mode, targeting the
/// configured server host and HTTP port.
pub fn game_arguments_for_host(
    stable_id: &str,
    server_host: &str,
    http_port: u16,
) -> Result<Vec<String>, String> {
    let Some(declaration) = declaration_for(stable_id)? else {
        return Ok(Vec::new());
    };
    let Some(mode) = &declaration.launch_mode else {
        return Ok(Vec::new());
    };
    let port = http_port.to_string();
    let loopback = "http://127.0.0.1:";
    let configured = format!("http://{server_host}:");
    Ok(mode
        .arguments
        .iter()
        .map(|argument| {
            argument
                .replace("{httpPort}", &port)
                .replace(loopback, &configured)
        })
        .collect())
}

/// Hash a normalized file tree without following symlinks, junctions, or reparse points.
pub fn tools_tree_sha256(directory: &Path) -> Result<String, String> {
    let files = collect_regular_files(directory)?;
    if files.is_empty() {
        return Err(format!("Tools tree has no files: {}", directory.display()));
    }
    let mut tree = Sha256::new();
    tree.update(b"openwf-legacy-tools-tree-v1\0");
    for (relative, path, size) in files {
        let digest = hash_file_sha256(&path)?;
        tree.update(relative.as_bytes());
        tree.update([0]);
        tree.update(size.to_le_bytes());
        tree.update(digest.as_bytes());
        tree.update(b"\n");
    }
    Ok(format!("{:x}", tree.finalize()))
}

fn collect_regular_files(directory: &Path) -> Result<Vec<(String, PathBuf, u64)>, String> {
    let root_meta = fs::symlink_metadata(directory)
        .map_err(|error| format!("inspect {}: {error}", directory.display()))?;
    if !root_meta.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(directory, &root_meta)
    {
        return Err(format!("{} is not a normal directory", directory.display()));
    }
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let mut entries = fs::read_dir(&current)
            .map_err(|error| format!("read {}: {error}", current.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("directory entry in {}: {error}", current.display()))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("inspect {}: {error}", path.display()))?;
            if crate::file_ops::is_forbidden_link_reparse(&path, &metadata) {
                return Err(format!(
                    "refusing symlink, junction, or reparse point: {}",
                    path.display()
                ));
            }
            if metadata.file_type().is_dir() {
                pending.push(path);
            } else if metadata.file_type().is_file() {
                let relative = path
                    .strip_prefix(directory)
                    .map_err(|error| format!("relative path: {error}"))?;
                let key = relative
                    .components()
                    .map(|component| match component {
                        Component::Normal(part) => part
                            .to_str()
                            .map(str::to_owned)
                            .ok_or_else(|| format!("non-UTF-8 Tools path: {}", path.display())),
                        _ => Err(format!("unexpected Tools path: {}", path.display())),
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .join("/");
                files.push((key, path, metadata.len()));
            } else {
                return Err(format!(
                    "refusing non-regular entry in Tools tree: {}",
                    path.display()
                ));
            }
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn hash_file_sha256(path: &Path) -> Result<String, String> {
    crate::file_ops::sha256_file(path).map_err(|error| format!("hash {}: {error}", path.display()))
}

fn tools_bundle_policy() -> Result<&'static ToolsBundleRequirement, String> {
    policy()?
        .fixes
        .iter()
        .find_map(|declaration| declaration.requires_tools_bundle.as_ref())
        .ok_or_else(|| "no Tools bundle requirement is declared in legacy-fixes.json".to_owned())
}

fn tools_bundle_path(root: &Path, requirement: &ToolsBundleRequirement) -> PathBuf {
    LauncherLayout::new(root)
        .cache_dir()
        .join(&requirement.cache_directory)
}

fn tools_tree_ready(canonical_root: &Path) -> bool {
    let tools = canonical_root.join(TOOLS_DIRECTORY);
    collect_regular_files(&tools).is_ok_and(|files| !files.is_empty())
}

/// True when the canonical cache contains a safe, non-empty `Tools` directory.
fn tools_bundle_ready(root: &Path, requirement: &ToolsBundleRequirement) -> bool {
    tools_tree_ready(&tools_bundle_path(root, requirement))
}

fn tools_tree_is_ready(root: &Path) -> bool {
    tools_bundle_policy().is_ok_and(|requirement| tools_bundle_ready(root, requirement))
}

/// Compute the applied record for a supplied manual Tools tree when this exact
/// catalog row requires one. Ordinary rows never inherit it.
pub(crate) fn tools_bundle_input(
    root: &Path,
    stable_id: &str,
    version: &str,
) -> Result<Option<PlannedLegacyFix>, String> {
    let registry = policy()?;
    let Some(declaration) = registry.declaration_for_version(stable_id, version)? else {
        return Ok(None);
    };
    let Some(requirement) = &declaration.requires_tools_bundle else {
        return Ok(None);
    };
    let canonical = tools_bundle_path(root, requirement);
    if !tools_tree_ready(&canonical) {
        return Ok(None);
    }
    let digest = tools_tree_sha256(&canonical)?;
    Ok(Some(PlannedLegacyFix {
        id: requirement.id.clone(),
        sha256: digest,
        archive_source: None,
        tree_source: Some(requirement.cache_directory.clone()),
        size_bytes: None,
        destination: requirement.destination.clone(),
    }))
}

/// Pinned public Mega link and plaintext SHA-1 for the shared Tools bundle.
pub(crate) fn tools_bundle_mega_source() -> Result<(&'static str, &'static str), String> {
    let requirement = tools_bundle_policy()?;
    Ok((&requirement.mega_url, &requirement.upstream_cli_sha1))
}

pub(crate) fn requires_tools_bundle(stable_id: &str, version: &str) -> Result<bool, String> {
    Ok(policy()?
        .declaration_for_version(stable_id, version)?
        .is_some_and(|declaration| declaration.requires_tools_bundle.is_some()))
}

/// Inspect, validate and activate an already SHA-1-verified Mega archive as the
/// canonical Tools bundle cache. The temporary archive itself remains owned by
/// the caller. Extraction uses only the verified 7-Zip executable.
pub(crate) fn activate_downloaded_tools_archive(
    root: &Path,
    archive: &Path,
    seven_zip: &Path,
) -> Result<ToolsBundleReceipt, String> {
    let requirement = tools_bundle_policy()?;
    let canonical = tools_bundle_path(root, requirement);
    if canonical.exists() {
        return Err("A Tools bundle is already present in this launcher cache.".to_owned());
    }
    let stage = import_stage_directory(root, requirement)?;
    let result = extract_overlay_archive(seven_zip, archive, &stage, Some(TOOLS_DIRECTORY))
        .and_then(|()| {
            finish_tools_import(root, requirement, &stage).map_err(|error| error.message)
        });
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// The expected executable digest supplied by a pinned overlay, if any.
pub fn overlaid_executable_sha256(stable_id: &str) -> Result<Option<String>, String> {
    Ok(declaration_for(stable_id)?.and_then(|declaration| {
        declaration
            .supplemental_archives
            .iter()
            .find_map(|archive| archive.replaces_executable_sha256.clone())
    }))
}

/// Registry-declared supplemental archives in deterministic policy order.
pub(crate) fn supplemental_archives(
    stable_id: &str,
) -> Result<&'static [SupplementalArchive], String> {
    Ok(declaration_for(stable_id)?
        .map(|declaration| declaration.supplemental_archives.as_slice())
        .unwrap_or(&[]))
}

fn validate_planned_fixes(
    stable_id: &str,
    version: &str,
    planned: &[PlannedLegacyFix],
) -> Result<Vec<AppliedLegacyFix>, String> {
    let registry = policy()?;
    let Some(declaration) = registry.declaration_for_version(stable_id, version)? else {
        if planned.is_empty() {
            return Ok(Vec::new());
        }
        return Err(format!(
            "{stable_id} is not a legacy-fix row but its plan records {} fix(es)",
            planned.len()
        ));
    };
    let mut seen = HashSet::new();
    let mut applied = Vec::new();
    for archive in &declaration.supplemental_archives {
        let Some(item) = planned.iter().find(|item| item.id == archive.id) else {
            return Err(format!(
                "plan is missing declared legacy fix {}",
                archive.id
            ));
        };
        if !seen.insert(item.id.as_str()) {
            return Err(format!("plan repeats legacy fix {}", item.id));
        }
        if item.sha256 != archive.sha256
            || item.destination != archive.destination
            || item.size_bytes != Some(archive.size_bytes)
            || item.archive_source.as_deref() != Some(archive.cache_file.as_str())
            || item.tree_source.is_some()
        {
            return Err(format!(
                "plan legacy fix {} does not match its pinned declaration",
                item.id
            ));
        }
        applied.push(AppliedLegacyFix {
            id: item.id.clone(),
            sha256: item.sha256.clone(),
        });
    }
    if let Some(requirement) = &declaration.requires_tools_bundle {
        let Some(item) = planned.iter().find(|item| item.id == requirement.id) else {
            return Err(format!(
                "plan is missing declared Tools bundle {}",
                requirement.id
            ));
        };
        if !seen.insert(item.id.as_str()) {
            return Err(format!("plan repeats legacy fix {}", item.id));
        }
        validate_sha256("planned Tools tree digest", &item.sha256)?;
        if item.archive_source.is_some()
            || item.tree_source.as_deref() != Some(requirement.cache_directory.as_str())
            || item.size_bytes.is_some()
            || item.destination != requirement.destination
        {
            return Err(format!(
                "plan legacy fix {} does not match its Tools bundle declaration",
                item.id
            ));
        }
        applied.push(AppliedLegacyFix {
            id: item.id.clone(),
            sha256: item.sha256.clone(),
        });
    }
    if seen.len() != planned.len() {
        return Err("plan records an undeclared or duplicate legacy fix".to_owned());
    }
    Ok(applied)
}

/// Validate an install plan's legacy inputs against the pinned registry.
pub fn validate_planned(
    stable_id: &str,
    version: &str,
    planned: &[PlannedLegacyFix],
) -> Result<Vec<AppliedLegacyFix>, String> {
    validate_planned_fixes(stable_id, version, planned)
}

/// Verify cached overlay archives and the supplied Tools tree before staging.
pub fn verify_cached_inputs(fixes: &[CachedLegacyFix]) -> Result<(), String> {
    let mut ids = HashSet::new();
    for fix in fixes {
        validate_identifier("legacy fix ID", &fix.id)?;
        if !ids.insert(fix.id.as_str()) {
            return Err(format!("duplicate legacy fix input {}", fix.id));
        }
        validate_sha256("legacy fix digest", &fix.sha256)?;
        validate_destination(&fix.id, &fix.destination)?;
        match (&fix.archive, &fix.directory, fix.size_bytes) {
            (Some(archive), None, Some(size)) => {
                let metadata = fs::symlink_metadata(archive)
                    .map_err(|error| format!("inspect {}: {error}", archive.display()))?;
                if !metadata.file_type().is_file()
                    || crate::file_ops::is_forbidden_link_reparse(archive, &metadata)
                {
                    return Err(format!(
                        "legacy overlay {} is not a regular file",
                        archive.display()
                    ));
                }
                if metadata.len() != size {
                    return Err(format!(
                        "legacy overlay {} size mismatch: expected {size}, found {}",
                        archive.display(),
                        metadata.len()
                    ));
                }
                let actual = hash_file_sha256(archive)?;
                if !actual.eq_ignore_ascii_case(&fix.sha256) {
                    return Err(format!(
                        "legacy overlay {} SHA-256 mismatch: expected {}, got {actual}",
                        archive.display(),
                        fix.sha256
                    ));
                }
            }
            (None, Some(directory), None) => {
                if !tools_tree_ready(directory) {
                    return Err(format!(
                        "legacy Tools tree is missing a regular Tools folder: {}",
                        directory.display()
                    ));
                }
                let actual = tools_tree_sha256(directory)?;
                if !actual.eq_ignore_ascii_case(&fix.sha256) {
                    return Err(format!(
                        "legacy Tools tree digest changed: expected {}, got {actual}",
                        fix.sha256
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "legacy fix {} must be exactly one archive or one Tools tree",
                    fix.id
                ));
            }
        }
    }
    Ok(())
}

fn overlay_target(staged: &Path, destination: &str) -> PathBuf {
    if destination == "." {
        staged.to_path_buf()
    } else {
        let mut target = staged.to_path_buf();
        for part in destination.split(['\\', '/']) {
            target.push(part);
        }
        target
    }
}

/// Apply verified fix overlays to a fresh staged tree, never to the live instance.
pub fn apply_legacy_fixes(
    staged: &Path,
    work_directory: &Path,
    seven_zip: Option<&Path>,
    fixes: &[CachedLegacyFix],
) -> Result<Vec<AppliedLegacyFix>, String> {
    verify_cached_inputs(fixes)?;
    let mut applied = Vec::with_capacity(fixes.len());
    for (index, fix) in fixes.iter().enumerate() {
        let target = overlay_target(staged, &fix.destination);
        if let Some(archive) = &fix.archive {
            let seven_zip = seven_zip.ok_or_else(|| {
                format!(
                    "legacy overlay {} requires the maintained 7-Zip tool",
                    fix.id
                )
            })?;
            let scratch = work_directory
                .join("legacy-fixes")
                .join(format!("overlay-{index}"));
            extract_overlay_archive(seven_zip, archive, &scratch, None)?;
            crate::install_service::copy_tree(&scratch, &target, true, None)
                .map_err(|error| error.to_string())?;
        } else if let Some(directory) = &fix.directory {
            crate::install_service::copy_tree(directory, &target, true, None)
                .map_err(|error| error.to_string())?;
        }
        applied.push(AppliedLegacyFix {
            id: fix.id.clone(),
            sha256: fix.sha256.clone(),
        });
    }
    Ok(applied)
}

#[cfg(windows)]
fn hidden_7zip(seven_zip: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(seven_zip);
    command.creation_flags(crate::CREATE_NO_WINDOW);
    command
}

#[cfg(not(windows))]
fn hidden_7zip(seven_zip: &Path) -> Command {
    Command::new(seven_zip)
}

pub(crate) fn list_overlay_archive(seven_zip: &Path, archive: &Path) -> Result<String, String> {
    crate::toolchain::verify_seven_zip_tool(seven_zip)?;
    let output = hidden_7zip(seven_zip)
        .args(["l", "-slt"])
        .arg(archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("start 7-Zip listing {}: {error}", archive.display()))?;
    if !output.status.success() {
        return Err(format!(
            "7-Zip could not list {}: {}",
            archive.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Inspect a 7-Zip `l -slt` listing before anything is extracted.
///
/// Every member must be a relative path without traversal, drive-relative or
/// absolute components, alternate data streams, or links. The check is also
/// applied to malformed listing blocks so unknown shapes fail closed.
fn validate_overlay_listing(
    listing: &str,
    required_top_directory: Option<&str>,
) -> Result<Vec<String>, String> {
    let members = crate::archive_safety::validate_seven_zip_listing(listing)?;
    if let Some(required) = required_top_directory {
        for member in &members {
            let first = member.split('/').next().unwrap_or_default();
            if !first.eq_ignore_ascii_case(required) {
                return Err(format!(
                    "archive member is outside the required {required} folder: {member:?}"
                ));
            }
        }
    }
    Ok(members)
}

fn validate_extracted_overlay(root: &Path) -> Result<(), String> {
    let files = collect_regular_files(root)?;
    if files.is_empty() {
        return Err("archive extraction yielded no regular files".to_owned());
    }
    Ok(())
}

pub(crate) fn extract_overlay_archive(
    seven_zip: &Path,
    archive: &Path,
    scratch: &Path,
    required_top_directory: Option<&str>,
) -> Result<(), String> {
    let listing = list_overlay_archive(seven_zip, archive)?;
    validate_overlay_listing(&listing, required_top_directory)?;
    fs::create_dir_all(scratch).map_err(|error| {
        format!(
            "create overlay extraction folder {}: {error}",
            scratch.display()
        )
    })?;
    crate::toolchain::verify_seven_zip_tool(seven_zip)?;
    let output = hidden_7zip(seven_zip)
        .args(["x"])
        .arg(archive)
        .arg(format!("-o{}", scratch.display()))
        .args(["-y", "-bb0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("start 7-Zip overlay extraction: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "7-Zip could not extract a legacy overlay: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    validate_extracted_overlay(scratch)?;
    Ok(())
}

fn import_stage_directory(
    root: &Path,
    requirement: &ToolsBundleRequirement,
) -> Result<PathBuf, String> {
    let parent = tools_bundle_path(root, requirement)
        .parent()
        .ok_or_else(|| "Tools bundle cache has no parent".to_owned())?
        .to_path_buf();
    fs::create_dir_all(&parent)
        .map_err(|error| format!("create Tools bundle cache {}: {error}", parent.display()))?;
    let stamp = chrono::Utc::now().timestamp_millis();
    Ok(parent.join(format!(".tools-import-{stamp}-{}", std::process::id())))
}

fn finish_tools_import(
    root: &Path,
    requirement: &ToolsBundleRequirement,
    stage: &Path,
) -> Result<ToolsBundleReceipt, SessionCommandError> {
    let canonical = tools_bundle_path(root, requirement);
    if canonical.exists() {
        return Err(SessionCommandError::new(
            "tools_bundle_exists",
            "A Tools bundle is already present in this launcher cache.",
            false,
        ));
    }
    if !tools_tree_ready(stage) {
        return Err(SessionCommandError::new(
            "tools_bundle_invalid",
            "The selected Tools input must contain a normal, non-empty Tools folder.",
            false,
        ));
    }
    let files = collect_regular_files(stage)
        .map_err(|message| SessionCommandError::new("tools_bundle_invalid", message, false))?;
    let bytes = files.iter().map(|item| item.2).sum();
    let tree_sha256 = tools_tree_sha256(stage)
        .map_err(|message| SessionCommandError::new("tools_bundle_invalid", message, false))?;
    fs::rename(stage, &canonical).map_err(|error| {
        SessionCommandError::new(
            "tools_bundle_import_failed",
            format!("Could not activate the supplied Tools bundle: {error}"),
            true,
        )
    })?;
    Ok(ToolsBundleReceipt {
        id: requirement.id.clone(),
        label: requirement.label.clone(),
        cache_directory: requirement.cache_directory.clone(),
        tree_sha256,
        files: files.len(),
        bytes,
    })
}

fn import_tools_bundle_archive(
    root: &Path,
    selected: &Path,
) -> Result<ToolsBundleReceipt, SessionCommandError> {
    let toolchain = crate::toolchain::load_toolchain_policy().map_err(|error| {
        SessionCommandError::new("legacy_fixes_invalid", error.to_string(), false)
    })?;
    let seven_zip = LauncherLayout::new(root)
        .resolve_root_relative(&toolchain.seven_zip_executable)
        .map_err(|message| SessionCommandError::new("legacy_fixes_invalid", message, false))?;
    if !seven_zip.is_file() {
        return Err(SessionCommandError::new(
            "seven_zip_missing",
            "The launcher's verified 7-Zip tool is not installed yet. Finish runtime setup or provide the Tools folder instead.",
            false,
        ));
    }
    import_tools_bundle_archive_with_tool(root, selected, &seven_zip)
}

fn import_tools_bundle_archive_with_tool(
    root: &Path,
    selected: &Path,
    seven_zip: &Path,
) -> Result<ToolsBundleReceipt, SessionCommandError> {
    let requirement = tools_bundle_policy()
        .map_err(|message| SessionCommandError::new("legacy_fixes_invalid", message, false))?;
    let canonical = tools_bundle_path(root, requirement);
    if canonical.exists() {
        return Err(SessionCommandError::new(
            "tools_bundle_exists",
            "A Tools bundle is already present in this launcher cache.",
            false,
        ));
    }
    let extension = selected
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(extension.as_deref(), Some("7z" | "zip")) {
        return Err(SessionCommandError::new(
            "tools_bundle_invalid",
            "Choose a Tools archive ending in .7z or .zip.",
            false,
        ));
    }
    let stage = import_stage_directory(root, requirement)
        .map_err(|message| SessionCommandError::new("tools_bundle_import_failed", message, true))?;
    let result = extract_overlay_archive(seven_zip, selected, &stage, Some(TOOLS_DIRECTORY))
        .map_err(|message| SessionCommandError::new("tools_bundle_invalid", message, false))
        .and_then(|()| finish_tools_import(root, requirement, &stage));
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

fn import_tools_bundle_folder(
    root: &Path,
    selected: &Path,
) -> Result<ToolsBundleReceipt, SessionCommandError> {
    let requirement = tools_bundle_policy()
        .map_err(|message| SessionCommandError::new("legacy_fixes_invalid", message, false))?;
    let canonical = tools_bundle_path(root, requirement);
    if canonical.exists() {
        return Err(SessionCommandError::new(
            "tools_bundle_exists",
            "A Tools bundle is already present in this launcher cache.",
            false,
        ));
    }
    let chosen = fs::symlink_metadata(selected).map_err(|error| {
        SessionCommandError::new(
            "tools_bundle_invalid",
            format!("The selected Tools folder could not be inspected: {error}"),
            false,
        )
    })?;
    if !chosen.file_type().is_dir() || crate::file_ops::is_forbidden_link_reparse(selected, &chosen)
    {
        return Err(SessionCommandError::new(
            "tools_bundle_invalid",
            "Choose a normal local Tools folder, not a shortcut or reparse point.",
            false,
        ));
    }
    let nested = selected.join(TOOLS_DIRECTORY);
    let tools_source = if selected
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(TOOLS_DIRECTORY))
        && collect_regular_files(selected).is_ok_and(|files| !files.is_empty())
    {
        selected.to_path_buf()
    } else if nested.is_dir() && collect_regular_files(&nested).is_ok_and(|files| !files.is_empty())
    {
        nested
    } else {
        return Err(SessionCommandError::new(
            "tools_bundle_invalid",
            "Choose the extracted Tools folder itself, or a folder that contains a non-empty Tools subfolder.",
            false,
        ));
    };
    let stage = import_stage_directory(root, requirement)
        .map_err(|message| SessionCommandError::new("tools_bundle_import_failed", message, true))?;
    let result = (|| -> Result<ToolsBundleReceipt, SessionCommandError> {
        fs::create_dir_all(&stage).map_err(|error| {
            SessionCommandError::new(
                "tools_bundle_import_failed",
                format!("Could not create Tools bundle staging: {error}"),
                true,
            )
        })?;
        crate::install_service::copy_tree(&tools_source, &stage.join(TOOLS_DIRECTORY), false, None)
            .map_err(|error| {
                SessionCommandError::new("tools_bundle_invalid", error.to_string(), false)
            })?;
        finish_tools_import(root, requirement, &stage)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

async fn ensure_tools_import_allowed(
    paths: &AppPaths,
    jobs: &JobManager,
    sessions: &SessionManager,
) -> Result<(), SessionCommandError> {
    if paths.needs_setup() {
        return Err(SessionCommandError::new(
            "runtime_not_ready",
            "Finish setting up OpenWF in Settings before supplying a Tools bundle.",
            false,
        ));
    }
    sessions.reap_exited_game().await;
    if jobs.has_active() {
        return Err(SessionCommandError::new(
            "tools_bundle_jobs_active",
            "Wait for the active job to finish before supplying a Tools bundle.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(SessionCommandError::new(
            "tools_bundle_session_active",
            "Stop the OpenWF session before supplying a Tools bundle.",
            true,
        ));
    }
    Ok(())
}

/// Native archive picker. The webview never supplies a source or destination path.
#[tauri::command]
pub async fn pick_tools_bundle_archive(
    window: tauri::Window,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<Option<ToolsBundleReceipt>, SessionCommandError> {
    ensure_tools_import_allowed(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
    )
    .await?;
    let root = paths.root().to_owned();
    let Some(selected) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Choose the Tools bundle archive")
        .add_filter("Tools archive (.7z or .zip)", &["7z", "zip"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    let Ok(_maintenance) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "tools_bundle_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    ensure_tools_import_allowed(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
    )
    .await?;
    let selected = selected.path().to_path_buf();
    let receipt =
        tokio::task::spawn_blocking(move || import_tools_bundle_archive(&root, &selected))
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "tools_bundle_worker_failed",
                    format!("The Tools archive import stopped unexpectedly: {error}"),
                    true,
                )
            })??;
    Ok(Some(receipt))
}

/// Native folder picker for an already extracted Tools folder.
#[tauri::command]
pub async fn pick_tools_bundle_folder(
    window: tauri::Window,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<Option<ToolsBundleReceipt>, SessionCommandError> {
    ensure_tools_import_allowed(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
    )
    .await?;
    let root = paths.root().to_owned();
    let Some(selected) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_title("Choose the extracted Tools folder")
        .pick_folder()
        .await
    else {
        return Ok(None);
    };
    let Ok(_maintenance) = crate::update_service::MAINTENANCE_LOCK.try_lock() else {
        return Err(SessionCommandError::new(
            "tools_bundle_busy",
            "Another update, repair, or maintenance operation is already running.",
            true,
        ));
    };
    ensure_tools_import_allowed(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
    )
    .await?;
    let selected = selected.path().to_path_buf();
    let receipt = tokio::task::spawn_blocking(move || import_tools_bundle_folder(&root, &selected))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "tools_bundle_worker_failed",
                format!("The Tools folder import stopped unexpectedly: {error}"),
                true,
            )
        })??;
    Ok(Some(receipt))
}

/// Supplies the Chat server readiness check with the same registry truth.
pub fn tools_bundle_is_supplied(root: &Path) -> bool {
    tools_tree_is_ready(root)
}

#[cfg(test)]
pub(crate) fn test_seven_zip() -> PathBuf {
    if let Some(configured) = std::env::var_os("OPENWF_TEST_SEVEN_ZIP") {
        let path = PathBuf::from(configured);
        assert!(path.is_file(), "OPENWF_TEST_SEVEN_ZIP is not a file");
        return path;
    }
    for candidate in [
        r"C:\Program Files\7-Zip\7z.exe",
        r"C:\Program Files (x86)\7-Zip\7z.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return path;
        }
    }
    panic!("legacy overlay tests need 7-Zip (set OPENWF_TEST_SEVEN_ZIP)");
}

#[cfg(test)]
mod tests {
    use super::{
        AppliedLegacyFix, CachedLegacyFix, LEGACY_FIXES_JSON, LegacyFixRegistry, TOOLS_MEGA_URL,
        apply_legacy_fixes, game_arguments, import_tools_bundle_archive,
        import_tools_bundle_archive_with_tool, import_tools_bundle_folder,
        overlaid_executable_sha256, required_bootstrapper_dll, test_seven_zip, tools_bundle_input,
        tools_tree_ready, tools_tree_sha256, validate_overlay_listing,
    };
    use openwf_core::catalog::{CatalogKind, CatalogSnapshot};
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    const FOUR_ARCHIVES: [(&str, &str, u64, &str, &str); 4] = [
        (
            "steam:174676543101364914",
            "https://about.openwf.io/supplementals/24.2.0%20hacky%20font%20patch.7z",
            11856,
            "898f6e0612da8db8704cec1999fb76f0d323af5d5a06410dcc6c5438b08b1167",
            "font-patch-24.2.0",
        ),
        (
            "steam:585340885135755161",
            "https://about.openwf.io/supplementals/11.5.4%20hacky%20crash%20fix.7z",
            43005242,
            "dbc49811f5b047ba9f7c277dd44181f00a338a7480aba10c217ef85567047dac",
            "crash-fix-11.5.4",
        ),
        (
            "steam:2135033526713381905",
            "https://about.openwf.io/supplementals/11.1.3%20hacky%20font%20patch.7z",
            21422260,
            "84f8d42ca6bb239dc1cab90c47d7966ad06e0138223024f5a4c20fa636f8cedf",
            "font-patch-11.1.3",
        ),
        (
            "steam:1806108333186250272",
            "https://about.openwf.io/supplementals/9.5.3%20hacky%20crash%20fix.7z",
            2349020,
            "c62474b0b03e1a407824112fb35f08963fbefba1459fc79281f24243144e524e",
            "crash-fix-9.5.3",
        ),
    ];

    const TOOLS_IDS: [&str; 11] = [
        "steam:7055925076570413672",
        "steam:232461576962714068",
        "steam:567734397704178704",
        "steam:5952644847955190118",
        "steam:7377933404197762308",
        "steam:6368936033089773713",
        "steam:1212629036031221707",
        "steam:1048315274024428186",
        "steam:6636116079410913663",
        "steam:8779732662024957928",
        "steam:7091405412400346572",
    ];

    const U8_IDS: [&str; 5] = [
        "steam:9176710083987114410",
        "steam:3767535784967645478",
        "steam:588705282697359018",
        "steam:4151868779723562813",
        "steam:1214562332840994196",
    ];

    #[test]
    fn embedded_registry_pins_verified_archives_tools_chat_and_u8_launch_modes() {
        let registry = LegacyFixRegistry::from_json(LEGACY_FIXES_JSON).expect("valid registry");
        assert_eq!(registry.schema_version, 1);
        assert_eq!(registry.fixes.len(), 20);

        for (stable_id, url, size, sha256, archive_id) in FOUR_ARCHIVES {
            let declaration = registry.declaration(stable_id).expect("archive row");
            assert_eq!(declaration.supplemental_archives.len(), 1);
            let archive = &declaration.supplemental_archives[0];
            assert_eq!(archive.id, archive_id);
            assert_eq!(archive.url, url);
            assert_eq!(archive.size_bytes, size);
            assert_eq!(archive.sha256, sha256);
            assert_eq!(archive.destination, ".");
            assert!(archive.cache_file.starts_with(r"fixes\"));
            assert!(archive.cache_file.ends_with(".7z"));
            assert!(declaration.requires_tools_bundle.is_none());
            assert!(!declaration.requires_chat_server);
            assert!(declaration.launch_mode.is_none());
            assert!(url.starts_with("https://about.openwf.io/supplementals/"));
        }
        assert_eq!(
            overlaid_executable_sha256("steam:585340885135755161").unwrap(),
            Some("89282e1c65c2fb412ee8cae6d01d869e135c5f62403101f33c54bd84d299b484".to_owned())
        );

        let tools: Vec<_> = registry
            .fixes
            .iter()
            .filter(|declaration| declaration.requires_tools_bundle.is_some())
            .map(|declaration| declaration.stable_id.as_str())
            .collect();
        assert_eq!(tools, TOOLS_IDS);
        for stable_id in TOOLS_IDS {
            let requirement = registry
                .declaration(stable_id)
                .and_then(|declaration| declaration.requires_tools_bundle.as_ref())
                .expect("Tools requirement");
            assert_eq!(requirement.mega_url, TOOLS_MEGA_URL);
            assert_eq!(
                requirement.upstream_cli_archive_name,
                "Tools folder from 2015.10.21.12.48.7z"
            );
            assert_eq!(
                requirement.upstream_cli_sha1,
                "0e7a13ce07cf83db22c68182d69d76ab050a8514"
            );
            assert_eq!(requirement.cache_directory, r"fixes\tools-2015.10.21.12.48");
            assert!(requirement.mega_url.starts_with("https://mega.nz/file/"));
        }
        assert_eq!(
            registry
                .fixes
                .iter()
                .filter(|declaration| declaration.requires_chat_server)
                .map(|declaration| declaration.stable_id.as_str())
                .collect::<Vec<_>>(),
            vec!["steam:232461576962714068"]
        );

        let no_dll: Vec<_> = registry
            .fixes
            .iter()
            .filter(|declaration| {
                declaration
                    .launch_mode
                    .as_ref()
                    .is_some_and(|mode| mode.bootstrapper_dll.is_none())
            })
            .map(|declaration| declaration.stable_id.as_str())
            .collect();
        assert_eq!(no_dll, U8_IDS);
        for stable_id in U8_IDS {
            let version = &registry.declaration(stable_id).unwrap().version;
            assert_eq!(required_bootstrapper_dll(stable_id, version).unwrap(), None);
            assert_eq!(
                game_arguments(stable_id, 18081).unwrap(),
                vec!["-webserver:http://127.0.0.1:18081/api/".to_owned()]
            );
        }
        assert_eq!(
            game_arguments("steam:174676543101364914", 18081).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            required_bootstrapper_dll("steam:174676543101364914", "24.2.0").unwrap(),
            Some("wtsapi32.dll".to_owned())
        );

        let snapshot: CatalogSnapshot =
            serde_json::from_str(include_str!("../../resources/catalog/seed.json"))
                .expect("bundled seed");
        for declaration in &registry.fixes {
            let row = snapshot
                .entries
                .iter()
                .find(|entry| entry.stable_id == declaration.stable_id)
                .expect("registry row exists in seed");
            assert_eq!(row.kind, CatalogKind::SteamRelease);
            assert_eq!(row.version_text, declaration.version);
        }
    }

    #[test]
    fn registry_schema_rejects_unknown_fields_and_unsafe_or_unpinned_artifacts() {
        let original: serde_json::Value =
            serde_json::from_str(LEGACY_FIXES_JSON).expect("registry JSON value");
        let rejects = |mutate: &dyn Fn(&mut serde_json::Value)| {
            let mut value = original.clone();
            mutate(&mut value);
            assert!(
                LegacyFixRegistry::from_json(&value.to_string()).is_err(),
                "mutation should be rejected: {value}"
            );
        };
        rejects(&|value| value["unexpected"] = serde_json::json!(true));
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["unexpected"] = serde_json::json!(true)
        });
        rejects(&|value| value["schemaVersion"] = serde_json::json!(2));
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["url"] =
                serde_json::json!("http://about.openwf.io/supplementals/fix.7z")
        });
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["url"] =
                serde_json::json!("https://example.invalid/supplementals/fix.7z")
        });
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["sizeBytes"] = serde_json::json!(0)
        });
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["sha256"] = serde_json::json!("abc")
        });
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["destination"] =
                serde_json::json!(r"..\outside")
        });
        rejects(&|value| {
            value["fixes"][0]["supplementalArchives"][0]["cacheFile"] =
                serde_json::json!(r"..\outside.7z")
        });
        rejects(&|value| {
            value["fixes"][4]["requiresToolsBundle"]["megaUrl"] =
                serde_json::json!("https://example.invalid/tools")
        });
        rejects(&|value| {
            let duplicate = value["fixes"][0].clone();
            value["fixes"].as_array_mut().unwrap().push(duplicate);
        });
    }

    #[test]
    fn overlay_listing_rejects_traversal_absolute_links_and_case_collisions() {
        let valid = "Listing archive\nPath = archive.7z\n----------\nPath = Cache.Windows\nAttributes = D....\n\nPath = Cache.Windows\\H.Font.cache\nSize = 1\n\nPath = Warframe.x64.exe\nSize = 2\n";
        assert_eq!(
            validate_overlay_listing(valid, None).unwrap(),
            vec![
                "Cache.Windows",
                "Cache.Windows/H.Font.cache",
                "Warframe.x64.exe"
            ]
        );
        for bad_path in [
            r"..\outside.txt",
            "../outside.txt",
            r"Cache.Windows\..\outside.txt",
            r"C:\outside.txt",
            r"\outside.txt",
            "/outside.txt",
            r"Cache.Windows\file.txt:stream",
        ] {
            let listing = format!("header\n----------\nPath = {bad_path}\nSize = 1\n");
            assert!(
                validate_overlay_listing(&listing, None).is_err(),
                "{bad_path}"
            );
        }
        for link_line in [
            "Symbolic Link = ..\\outside.txt",
            "Hard Link = Cache.Windows\\H.Font.cache",
            "Link = another-member",
        ] {
            let listing = format!("header\n----------\nPath = safe.txt\nSize = 1\n{link_line}\n");
            assert!(
                validate_overlay_listing(&listing, None).is_err(),
                "{link_line}"
            );
        }
        let collision = "header\n----------\nPath = Cache.Windows\\H.Font.cache\n\nPath = cache.windows\\h.font.cache\n";
        assert!(validate_overlay_listing(collision, None).is_err());
        let wrong_root = "header\n----------\nPath = Other\\file.txt\n";
        assert!(validate_overlay_listing(wrong_root, Some("Tools")).is_err());
    }

    #[test]
    fn synthetic_overlay_extracts_to_scratch_then_overlays_only_the_staged_tree() {
        let root = tempdir().unwrap();
        let seven_zip = test_seven_zip();
        let source = root.path().join("archive-source");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("H.TextureDx9_en.cache"), b"fixed font cache").unwrap();
        fs::write(source.join("nested").join("extra.toc"), b"fixed toc").unwrap();
        let archive = root.path().join("synthetic.7z");
        let status = Command::new(&seven_zip)
            .current_dir(&source)
            .args(["a", "-t7z", "-y"])
            .arg(&archive)
            .arg("*")
            .status()
            .unwrap();
        assert!(status.success());
        let sha256 = super::hash_file_sha256(&archive).unwrap();
        let staged = root.path().join("staged");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("H.TextureDx9_en.cache"), b"old font cache").unwrap();
        let work = root.path().join("Launcher/work/installs");
        fs::create_dir_all(&work).unwrap();
        let inputs = vec![CachedLegacyFix {
            id: "font-patch-24.2.0".to_owned(),
            sha256: sha256.clone(),
            archive: Some(archive),
            directory: None,
            size_bytes: Some(
                fs::metadata(root.path().join("synthetic.7z"))
                    .unwrap()
                    .len(),
            ),
            destination: ".".to_owned(),
        }];
        let applied = apply_legacy_fixes(&staged, &work, Some(&seven_zip), &inputs).unwrap();
        assert_eq!(
            applied,
            vec![AppliedLegacyFix {
                id: "font-patch-24.2.0".to_owned(),
                sha256
            }]
        );
        assert_eq!(
            fs::read(staged.join("H.TextureDx9_en.cache")).unwrap(),
            b"fixed font cache"
        );
        assert_eq!(
            fs::read(staged.join("nested").join("extra.toc")).unwrap(),
            b"fixed toc"
        );
        assert!(
            work.join("legacy-fixes").join("overlay-0").is_dir(),
            "extraction remains isolated in work scratch until commit cleanup"
        );
    }

    #[test]
    fn local_tools_picker_normalizes_folder_and_verified_archive_once() {
        let root = tempdir().unwrap();
        let source_parent = tempdir().unwrap();
        let provided = source_parent.path().join("provided");
        fs::create_dir_all(provided.join("Tools").join("sub")).unwrap();
        fs::write(
            provided.join("Tools").join("sub").join("tool.bin"),
            b"local tool bytes",
        )
        .unwrap();
        let receipt = import_tools_bundle_folder(root.path(), &provided).expect("folder import");
        assert_eq!(receipt.id, "tools-2015.10.21.12.48");
        assert_eq!(receipt.files, 1);
        assert_eq!(receipt.bytes, 16);
        let canonical = root
            .path()
            .join("Launcher/cache")
            .join("fixes")
            .join("tools-2015.10.21.12.48");
        assert_eq!(
            fs::read(canonical.join("Tools").join("sub").join("tool.bin")).unwrap(),
            b"local tool bytes"
        );
        assert_eq!(receipt.tree_sha256, tools_tree_sha256(&canonical).unwrap());
        assert!(tools_tree_ready(&canonical));
        let again = import_tools_bundle_folder(root.path(), &provided).unwrap_err();
        assert_eq!(again.code, "tools_bundle_exists");
        let planned = tools_bundle_input(root.path(), "steam:232461576962714068", "16.5.5")
            .unwrap()
            .expect("manual Tools input");
        assert_eq!(planned.id, "tools-2015.10.21.12.48");
        assert_eq!(planned.sha256, receipt.tree_sha256);
        assert_eq!(
            planned.tree_source.as_deref(),
            Some(r"fixes\tools-2015.10.21.12.48")
        );
        assert!(
            tools_bundle_input(root.path(), "steam:174676543101364914", "24.2.0")
                .unwrap()
                .is_none(),
            "ordinary rows never inherit the Tools tree"
        );

        let archive_root = tempdir().unwrap();
        let system_seven_zip = test_seven_zip();
        let archive_source = tempdir().unwrap();
        fs::create_dir_all(archive_source.path().join("Tools").join("data")).unwrap();
        fs::write(
            archive_source
                .path()
                .join("Tools")
                .join("data")
                .join("info.txt"),
            b"archive tool bytes",
        )
        .unwrap();
        let archive = archive_root.path().join("tools-supplied.zip");
        let status = Command::new(test_seven_zip())
            .current_dir(archive_source.path())
            .args(["a", "-tzip", "-y"])
            .arg(&archive)
            .arg("Tools")
            .status()
            .unwrap();
        assert!(status.success());
        let receipt =
            import_tools_bundle_archive_with_tool(archive_root.path(), &archive, &system_seven_zip)
                .expect("zip import");
        assert_eq!(receipt.files, 1);
        assert_eq!(receipt.bytes, 18);
        let canonical = archive_root
            .path()
            .join("Launcher/cache")
            .join("fixes")
            .join("tools-2015.10.21.12.48");
        assert_eq!(
            fs::read(canonical.join("Tools").join("data").join("info.txt")).unwrap(),
            b"archive tool bytes"
        );
        assert_eq!(receipt.tree_sha256, tools_tree_sha256(&canonical).unwrap());
    }

    #[test]
    fn tools_archive_import_refuses_a_tampered_cached_seven_zip_before_execution() {
        let root = tempdir().unwrap();
        let cached_tool = root.path().join("Launcher/tools").join("7z");
        fs::create_dir_all(&cached_tool).unwrap();
        fs::write(cached_tool.join("7z.exe"), b"tampered executable").unwrap();
        let archive = root.path().join("tools-supplied.zip");
        fs::write(&archive, b"not a real archive").unwrap();
        let error = import_tools_bundle_archive(root.path(), &archive).unwrap_err();
        assert_eq!(error.code, "tools_bundle_invalid");
        assert!(
            error.message.contains("integrity verification")
                || error.message.contains("SHA-256 mismatch")
                || error.message.contains("7-Zip"),
            "unexpected error: {}",
            error.message
        );
    }
}
