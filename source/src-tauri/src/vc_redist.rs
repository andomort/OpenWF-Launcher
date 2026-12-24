//! Detect and install Microsoft Windows runtimes required by OpenWF and its
//! installed game builds.
//!
//! The server always requires the Visual C++ 2015-2022 x64 runtime. Older
//! builds can additionally import MSVC 2010-2022 x86/x64 libraries or legacy
//! DirectX June 2010 DLLs. Those dependencies come only from bounded PE import
//! table reads of the installed executable and adjacent DLLs; there is no
//! version-number table. Installation is restricted to verified Microsoft
//! Authenticode downloads over HTTPS and one elevated setup per missing
//! package, with a fresh temporary extraction directory for DirectX.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString, c_void};
use std::fs;
use std::future::Future;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::State;

use crate::download::{DownloadError, DownloadRequest, download_with_host_allowlist};
use crate::installed_manifest::load_manifest;
use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::pe_imports::{PeArchitecture, parse_imports_from_file};
use crate::session_service::{AppPaths, SessionCommandError, SessionManager};
use crate::update_service::MAINTENANCE_LOCK;

pub(crate) const VC_REDIST_REQUIRED_MESSAGE: &str = "Microsoft Visual C++ Redistributable (x64) is required to run the local OpenWF server and Warframe, and is not installed on this PC.";
const BASE_X64_RUNTIME_DLLS: [&str; 3] = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"];
const SERVER_REQUIREMENT_OWNER: &str = "OpenWF server";
const DIRECTX_REDIST_URL: &str = "https://download.microsoft.com/download/8/4/A/84A35BF1-DAFE-4AE8-82AF-AD2AE20B6B14/directx_Jun2010_redist.exe";
const VC14_X64_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";
const VC14_X86_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x86.exe";
const VC12_X64_URL: &str = "https://aka.ms/highdpimfc2013x64enu";
const VC12_X86_URL: &str = "https://aka.ms/highdpimfc2013x86enu";
const VC11_X64_URL: &str = "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x64.exe";
const VC11_X86_URL: &str = "https://download.microsoft.com/download/1/6/B/16B06F60-3B20-4FF2-B699-5E9B7962F9AE/VSU_4/vcredist_x86.exe";
const VC10_X64_URL: &str = "https://download.microsoft.com/download/1/6/5/165255E7-1014-4D0A-B094-B6A430A6BFFC/vcredist_x64.exe";
const VC10_X86_URL: &str = "https://download.microsoft.com/download/1/6/5/165255E7-1014-4D0A-B094-B6A430A6BFFC/vcredist_x86.exe";
const DIRECTX_SCRATCH_BASE: &str = "windows-prerequisite-scratch";
static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);
static PREREQUISITE_DOWNLOAD_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PrerequisiteId {
    #[serde(rename = "vc14_x64")]
    Vc14X64,
    #[serde(rename = "vc14_x86")]
    Vc14X86,
    #[serde(rename = "vc12_x64")]
    Vc12X64,
    #[serde(rename = "vc12_x86")]
    Vc12X86,
    #[serde(rename = "vc11_x64")]
    Vc11X64,
    #[serde(rename = "vc11_x86")]
    Vc11X86,
    #[serde(rename = "vc10_x64")]
    Vc10X64,
    #[serde(rename = "vc10_x86")]
    Vc10X86,
    #[serde(rename = "directx_jun2010")]
    DirectXJune2010,
}

impl PrerequisiteId {
    pub(crate) const ALL: [Self; 9] = [
        Self::Vc14X64,
        Self::Vc14X86,
        Self::Vc12X64,
        Self::Vc12X86,
        Self::Vc11X64,
        Self::Vc11X86,
        Self::Vc10X64,
        Self::Vc10X86,
        Self::DirectXJune2010,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Vc14X64 => "vc14_x64",
            Self::Vc14X86 => "vc14_x86",
            Self::Vc12X64 => "vc12_x64",
            Self::Vc12X86 => "vc12_x86",
            Self::Vc11X64 => "vc11_x64",
            Self::Vc11X86 => "vc11_x86",
            Self::Vc10X64 => "vc10_x64",
            Self::Vc10X86 => "vc10_x86",
            Self::DirectXJune2010 => "directx_jun2010",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallerKind {
    VcRedist,
    DirectXJune2010,
}

#[derive(Debug, Clone, Copy)]
struct PrerequisiteDefinition {
    id: PrerequisiteId,
    name: &'static str,
    url: &'static str,
    filename: &'static str,
    arguments: &'static str,
    kind: InstallerKind,
}

const PREREQUISITE_DEFINITIONS: [PrerequisiteDefinition; 9] = [
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc14X64,
        name: "Visual C++ 2015-2022 (x64)",
        url: VC14_X64_URL,
        filename: "vc_redist.x64.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc14X86,
        name: "Visual C++ 2015-2022 (x86)",
        url: VC14_X86_URL,
        filename: "vc_redist.x86.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc12X64,
        name: "Visual C++ 2013 (x64)",
        url: VC12_X64_URL,
        filename: "vcredist_2013_x64.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc12X86,
        name: "Visual C++ 2013 (x86)",
        url: VC12_X86_URL,
        filename: "vcredist_2013_x86.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc11X64,
        name: "Visual C++ 2012 (x64)",
        url: VC11_X64_URL,
        filename: "vcredist_2012_x64.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc11X86,
        name: "Visual C++ 2012 (x86)",
        url: VC11_X86_URL,
        filename: "vcredist_2012_x86.exe",
        arguments: "/install /passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc10X64,
        name: "Visual C++ 2010 (x64)",
        url: VC10_X64_URL,
        filename: "vcredist_2010_x64.exe",
        arguments: "/passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::Vc10X86,
        name: "Visual C++ 2010 (x86)",
        url: VC10_X86_URL,
        filename: "vcredist_2010_x86.exe",
        arguments: "/passive /norestart",
        kind: InstallerKind::VcRedist,
    },
    PrerequisiteDefinition {
        id: PrerequisiteId::DirectXJune2010,
        name: "DirectX End-User Runtime (June 2010)",
        url: DIRECTX_REDIST_URL,
        filename: "directx_Jun2010_redist.exe",
        arguments: "/silent",
        kind: InstallerKind::DirectXJune2010,
    },
];

fn prerequisite_definition(id: PrerequisiteId) -> &'static PrerequisiteDefinition {
    PREREQUISITE_DEFINITIONS
        .iter()
        .find(|definition| definition.id == id)
        .expect("every prerequisite id has a package definition")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VcRedistStatus {
    pub installed: bool,
    pub missing_dlls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingPrerequisite {
    pub id: PrerequisiteId,
    pub name: String,
    pub missing_dlls: Vec<String>,
    pub needed_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildPrerequisiteStatus {
    pub instance_id: String,
    pub version: String,
    pub architecture: Option<String>,
    pub missing_prerequisite_ids: Vec<PrerequisiteId>,
    pub missing_dlls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsPrerequisiteStatus {
    pub installed: bool,
    pub missing: Vec<MissingPrerequisite>,
    pub builds: Vec<BuildPrerequisiteStatus>,
    pub scan_warnings: Vec<String>,
}

impl WindowsPrerequisiteStatus {
    pub(crate) fn install_message(&self) -> String {
        let details = self
            .missing
            .iter()
            .map(|missing| {
                format!(
                    "{} (missing {}; needed by {})",
                    missing.name,
                    missing.missing_dlls.join(", "),
                    missing.needed_by.join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "Required Microsoft Windows runtimes are missing: {details}. Install the required runtimes before starting OpenWF; SpaceNinjaServer was not started."
        )
    }
}

fn detect_in_system_directory(system_directory: &Path) -> VcRedistStatus {
    let missing_dlls = BASE_X64_RUNTIME_DLLS
        .iter()
        .filter(|dll| !regular_file_exists(&system_directory.join(dll)))
        .map(|dll| (*dll).to_owned())
        .collect::<Vec<_>>();
    VcRedistStatus {
        installed: missing_dlls.is_empty(),
        missing_dlls,
    }
}

fn windows_root() -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn system_directories() -> (PathBuf, PathBuf) {
    let root = windows_root();
    (root.join("System32"), root.join("SysWOW64"))
}

/// Read-only, zero-elevation check for the three x64 MSVC 14.x runtime DLLs
/// required by the local OpenWF server. Kept for command compatibility.
#[tauri::command]
pub fn check_vc_redist_status() -> VcRedistStatus {
    detect_in_system_directory(&windows_root().join("System32"))
}

pub(crate) fn support_status_line(status: &VcRedistStatus) -> String {
    if status.installed {
        "Visual C++ x64 runtime: installed".to_owned()
    } else {
        format!(
            "Visual C++ x64 runtime: missing ({})",
            status.missing_dlls.join(", ")
        )
    }
}

pub(crate) fn support_status_lines(
    base: &VcRedistStatus,
    status: &WindowsPrerequisiteStatus,
) -> Vec<String> {
    let mut lines = vec![support_status_line(base)];
    if status.missing.is_empty() {
        lines.push("Windows runtime prerequisites: satisfied".to_owned());
    } else {
        for missing in &status.missing {
            lines.push(format!(
                "Windows runtime prerequisite missing: {} [{}] ({}); needed by {}",
                missing.name,
                missing.id.as_str(),
                missing.missing_dlls.join(", "),
                missing.needed_by.join(", ")
            ));
        }
    }
    for warning in &status.scan_warnings {
        lines.push(format!("Windows runtime scan warning: {warning}"));
    }
    lines
}

/// The official install URLs and every redirect target must stay on HTTPS at
/// `aka.ms` or a subdomain of `microsoft.com`, with no URL credentials.
pub(crate) fn is_allowed_microsoft_download_url(url: &reqwest::Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("aka.ms")
        || (host.len() > ".microsoft.com".len()
            && host.to_ascii_lowercase().ends_with(".microsoft.com"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallExit {
    Success,
    SuccessRebootOptional,
    Failed(u32),
}

fn classify_installer_exit(_kind: InstallerKind, exit_code: u32) -> InstallExit {
    // Both Microsoft setup families use Windows Installer's success codes.
    match exit_code {
        0 => InstallExit::Success,
        3010 => InstallExit::SuccessRebootOptional,
        other => InstallExit::Failed(other),
    }
}

fn redist_error(code: &str, message: impl Into<String>, retryable: bool) -> SessionCommandError {
    SessionCommandError::new(code, message, retryable)
}

fn remove_generated_installer(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn regular_file_exists(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.file_type().is_file() && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
}

fn safe_directory(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.file_type().is_dir() && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
}

fn file_exists_ignoring_case(directory: &Path, name: &str) -> bool {
    if !safe_directory(directory) {
        return false;
    }
    let direct = directory.join(name);
    if regular_file_exists(&direct) {
        return true;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name))
            && regular_file_exists(&entry.path())
    })
}

fn numeric_suffix_matches(name: &str, prefix: &str, minimum: u32, maximum: u32) -> bool {
    let Some(version) = name
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(".dll"))
    else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && version
            .parse::<u32>()
            .is_ok_and(|number| (minimum..=maximum).contains(&number))
}

fn is_directx_june2010_runtime_dll(name: &str) -> bool {
    numeric_suffix_matches(name, "d3dx9_", 24, 43)
        || numeric_suffix_matches(name, "d3dx10_", 33, 43)
        || numeric_suffix_matches(name, "d3dx11_", 42, 43)
        || numeric_suffix_matches(name, "d3dcompiler_", 33, 43)
        || numeric_suffix_matches(name, "d3dcsx_", 42, 43)
        || numeric_suffix_matches(name, "x3daudio1_", 0, 7)
        || numeric_suffix_matches(name, "xactengine2_", 0, 10)
        || numeric_suffix_matches(name, "xactengine3_", 0, 7)
        || numeric_suffix_matches(name, "xapofx1_", 0, 5)
        || numeric_suffix_matches(name, "xaudio2_", 0, 7)
        || numeric_suffix_matches(name, "xinput1_", 1, 3)
        || matches!(name, "d3dx10.dll" | "xinput9_1_0.dll")
}

/// Map an imported DLL to the Microsoft redistributable that provides it.
/// Unknown names and Windows API-set contracts are left to Windows.
fn prerequisite_for_dll(dll: &str, architecture: PeArchitecture) -> Option<PrerequisiteId> {
    let name = dll.to_ascii_lowercase();
    if name.starts_with("api-ms-win-") || name.starts_with("ext-ms-win-") {
        return None;
    }
    let vc14 = match architecture {
        PeArchitecture::X64 => PrerequisiteId::Vc14X64,
        PeArchitecture::X86 => PrerequisiteId::Vc14X86,
    };
    let vc12 = match architecture {
        PeArchitecture::X64 => PrerequisiteId::Vc12X64,
        PeArchitecture::X86 => PrerequisiteId::Vc12X86,
    };
    let vc11 = match architecture {
        PeArchitecture::X64 => PrerequisiteId::Vc11X64,
        PeArchitecture::X86 => PrerequisiteId::Vc11X86,
    };
    let vc10 = match architecture {
        PeArchitecture::X64 => PrerequisiteId::Vc10X64,
        PeArchitecture::X86 => PrerequisiteId::Vc10X86,
    };
    match name.as_str() {
        "vcruntime140.dll" | "msvcp140.dll" => Some(vc14),
        "vcruntime140_1.dll" if architecture == PeArchitecture::X64 => Some(vc14),
        "msvcp120.dll" | "msvcr120.dll" => Some(vc12),
        "msvcp110.dll" | "msvcr110.dll" => Some(vc11),
        "msvcp100.dll" | "msvcr100.dll" => Some(vc10),
        _ if is_directx_june2010_runtime_dll(&name) => Some(PrerequisiteId::DirectXJune2010),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct InstalledBuildTarget {
    instance_id: String,
    version: String,
    executable_name: String,
    directory: PathBuf,
}

#[derive(Debug, Clone)]
struct ScannedImage {
    directory: PathBuf,
    architecture: PeArchitecture,
    dlls: Vec<String>,
}

fn discover_installed_builds(
    root: &Path,
    only_instance: Option<&str>,
) -> Vec<InstalledBuildTarget> {
    let games = LauncherLayout::new(root).games_dir();
    if !safe_directory(&games) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&games) else {
        return Vec::new();
    };
    let mut paths = entries
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().to_str()?.to_owned();
            (crate::session_service::validate_instance_id(&id).is_ok()
                && only_instance.is_none_or(|wanted| wanted == id)
                && safe_directory(&entry.path()))
            .then_some((id, entry.path()))
        })
        .collect::<Vec<_>>();
    paths.sort_by(|left, right| left.0.cmp(&right.0));
    paths
        .into_iter()
        .map(|(id, directory)| {
            let manifest = load_manifest(&directory).ok();
            let version = manifest
                .as_ref()
                .map(|value| value.target_version.clone())
                .unwrap_or_else(|| id.clone());
            let executable_name = manifest
                .as_ref()
                .map(|value| value.executable_name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| {
                    if directory.join("Warframe.x64.exe").is_file() {
                        "Warframe.x64.exe".to_owned()
                    } else {
                        "Warframe.exe".to_owned()
                    }
                });
            InstalledBuildTarget {
                instance_id: id,
                version,
                executable_name,
                directory,
            }
        })
        .collect()
}

fn scan_image(
    path: &Path,
    directory: &Path,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<ScannedImage> {
    if !regular_file_exists(path) {
        return None;
    }
    match parse_imports_from_file(path) {
        Ok(imports) => Some(ScannedImage {
            directory: directory.to_owned(),
            architecture: imports.architecture,
            dlls: imports.dlls,
        }),
        Err(error) => {
            warnings.push(format!("{label}: could not read PE imports: {error}"));
            None
        }
    }
}

fn scan_build_target(
    target: &InstalledBuildTarget,
    warnings: &mut Vec<String>,
) -> (Option<PeArchitecture>, Vec<ScannedImage>) {
    let mut images = Vec::new();
    let main_path = target.directory.join(&target.executable_name);
    let main = scan_image(
        &main_path,
        &target.directory,
        &format!("{}: {}", target.version, target.executable_name),
        warnings,
    );
    let main_architecture = main.as_ref().map(|image| image.architecture);
    if main.is_none() && !regular_file_exists(&main_path) {
        warnings.push(format!(
            "{}: executable {} is missing",
            target.version, target.executable_name
        ));
    }
    images.extend(main);

    let mut directory_files = |directory: &Path, extensions: &[&str]| {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let mut files = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name().to_str()?.to_owned();
                let extension = Path::new(&name).extension()?.to_str()?.to_ascii_lowercase();
                extensions
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(&extension))
                    .then_some((name, path))
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, path) in files {
            if path == main_path {
                continue;
            }
            if let Some(image) = scan_image(
                &path,
                directory,
                &format!("{}: {}", target.version, name),
                warnings,
            ) {
                images.push(image);
            }
        }
    };
    directory_files(&target.directory, &["dll"]);
    let tools = target.directory.join("Tools");
    if safe_directory(&tools) {
        directory_files(&tools, &["dll", "exe"]);
    }
    (main_architecture, images)
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|existing| existing == value) {
        values.push(value.to_owned());
    }
}

#[derive(Debug, Default)]
struct PackageRequirement {
    missing_dlls: Vec<String>,
    needed_by: Vec<String>,
}

fn evaluate_prerequisites(
    root: &Path,
    system32: &Path,
    syswow64: &Path,
    only_instance: Option<&str>,
) -> WindowsPrerequisiteStatus {
    let base = detect_in_system_directory(system32);
    let mut requirements = BTreeMap::<PrerequisiteId, PackageRequirement>::new();
    if !base.installed {
        let entry = requirements.entry(PrerequisiteId::Vc14X64).or_default();
        for dll in &base.missing_dlls {
            push_unique(&mut entry.missing_dlls, dll);
        }
        push_unique(&mut entry.needed_by, SERVER_REQUIREMENT_OWNER);
    }

    let mut warnings = Vec::new();
    let mut builds = Vec::new();
    for target in discover_installed_builds(root, only_instance) {
        let mut missing_ids = BTreeSet::new();
        let mut build_missing = Vec::new();
        if !base.installed {
            missing_ids.insert(PrerequisiteId::Vc14X64);
            for dll in &base.missing_dlls {
                push_unique(&mut build_missing, dll);
            }
            let entry = requirements.entry(PrerequisiteId::Vc14X64).or_default();
            push_unique(&mut entry.needed_by, &target.version);
        }
        let (main_architecture, images) = scan_build_target(&target, &mut warnings);
        for image in images {
            let system_directory = match image.architecture {
                PeArchitecture::X64 => system32,
                PeArchitecture::X86 => syswow64,
            };
            for dll in &image.dlls {
                let Some(prerequisite_id) = prerequisite_for_dll(dll, image.architecture) else {
                    continue;
                };
                if file_exists_ignoring_case(&image.directory, dll)
                    || file_exists_ignoring_case(system_directory, dll)
                {
                    continue;
                }
                missing_ids.insert(prerequisite_id);
                push_unique(&mut build_missing, dll);
                let entry = requirements.entry(prerequisite_id).or_default();
                push_unique(&mut entry.missing_dlls, dll);
                push_unique(&mut entry.needed_by, &target.version);
            }
        }
        builds.push(BuildPrerequisiteStatus {
            instance_id: target.instance_id,
            version: target.version,
            architecture: main_architecture.map(|architecture| architecture.as_str().to_owned()),
            missing_prerequisite_ids: missing_ids.into_iter().collect(),
            missing_dlls: build_missing,
        });
    }
    warnings.sort();
    warnings.dedup();
    let missing = requirements
        .into_iter()
        .map(|(id, requirement)| MissingPrerequisite {
            id,
            name: prerequisite_definition(id).name.to_owned(),
            missing_dlls: requirement.missing_dlls,
            needed_by: requirement.needed_by,
        })
        .collect::<Vec<_>>();
    WindowsPrerequisiteStatus {
        installed: missing.is_empty(),
        missing,
        builds,
        scan_warnings: warnings,
    }
}

fn evaluate_base_only(system32: &Path) -> WindowsPrerequisiteStatus {
    let base = detect_in_system_directory(system32);
    let missing = if base.installed {
        Vec::new()
    } else {
        vec![MissingPrerequisite {
            id: PrerequisiteId::Vc14X64,
            name: prerequisite_definition(PrerequisiteId::Vc14X64)
                .name
                .to_owned(),
            missing_dlls: base.missing_dlls,
            needed_by: vec![SERVER_REQUIREMENT_OWNER.to_owned()],
        }]
    };
    WindowsPrerequisiteStatus {
        installed: missing.is_empty(),
        missing,
        builds: Vec::new(),
        scan_warnings: Vec::new(),
    }
}

fn prerequisite_status_for_root(
    root: &Path,
    needs_setup: bool,
    system32: &Path,
    syswow64: &Path,
) -> WindowsPrerequisiteStatus {
    if needs_setup {
        // First-run setup has no configured launcher root yet. Checking the
        // suggested/default path would inspect an unrelated folder and could
        // surface build requirements for games that are not owned by this
        // launcher configuration.
        evaluate_base_only(system32)
    } else {
        evaluate_prerequisites(root, system32, syswow64, None)
    }
}

pub(crate) fn check_windows_prerequisites_at(root: &Path) -> WindowsPrerequisiteStatus {
    let (system32, syswow64) = system_directories();
    prerequisite_status_for_root(root, false, &system32, &syswow64)
}

pub(crate) fn check_windows_prerequisites_for_launch(
    root: &Path,
    instance_id: &str,
) -> WindowsPrerequisiteStatus {
    let (system32, syswow64) = system_directories();
    evaluate_prerequisites(root, &system32, &syswow64, Some(instance_id))
}

/// Read-only status for all installed builds plus the base server runtime.
#[tauri::command]
pub async fn check_windows_prerequisites(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<WindowsPrerequisiteStatus, SessionCommandError> {
    let root = paths.root();
    let needs_setup = paths.needs_setup();
    match tokio::task::spawn_blocking(move || {
        let (system32, syswow64) = system_directories();
        prerequisite_status_for_root(&root, needs_setup, &system32, &syswow64)
    })
    .await
    {
        Ok(status) => Ok(status),
        Err(error) => {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "prerequisites.scan_worker_failed",
                &[("error", detail.as_str())],
            );
            let (system32, _) = system_directories();
            Ok(evaluate_base_only(&system32))
        }
    }
}

unsafe fn verify_microsoft_signer(
    state: windows_sys::Win32::Foundation::HANDLE,
) -> Result<(), String> {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_CONTEXT, CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_COMMON_NAME,
    };
    use windows_sys::Win32::Security::WinTrust::{
        WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
    };

    if state.is_null() {
        return Err("Windows did not return signer details for the verified file".to_owned());
    }
    let provider = unsafe { WTHelperProvDataFromStateData(state) };
    if provider.is_null() {
        return Err("Windows did not return the signer chain for the verified file".to_owned());
    }
    let signer = unsafe { WTHelperGetProvSignerFromChain(provider, 0, 0, 0) };
    if signer.is_null() {
        return Err("the verified file has no Authenticode signer".to_owned());
    }
    let provider_certificate = unsafe { WTHelperGetProvCertFromChain(signer, 0) };
    if provider_certificate.is_null() {
        return Err("the Authenticode signer has no certificate".to_owned());
    }
    let certificate: *const CERT_CONTEXT = unsafe { (*provider_certificate).pCert };
    if certificate.is_null() {
        return Err("the Authenticode signer certificate is unavailable".to_owned());
    }
    let common_name_oid = szOID_COMMON_NAME as *const c_void;
    let required = unsafe {
        CertGetNameStringW(
            certificate,
            CERT_NAME_ATTR_TYPE,
            0,
            common_name_oid,
            std::ptr::null_mut(),
            0,
        )
    };
    if required <= 1 {
        return Err("the Authenticode signer certificate has no common name".to_owned());
    }
    let mut buffer = vec![0_u16; required as usize];
    let written = unsafe {
        CertGetNameStringW(
            certificate,
            CERT_NAME_ATTR_TYPE,
            0,
            common_name_oid,
            buffer.as_mut_ptr(),
            required,
        )
    };
    if written == 0 || written > required {
        return Err("the Authenticode signer common name could not be read".to_owned());
    }
    let length = written.saturating_sub(1) as usize;
    let common_name = String::from_utf16_lossy(&buffer[..length]);
    if common_name
        .trim()
        .eq_ignore_ascii_case("Microsoft Corporation")
    {
        Ok(())
    } else {
        Err(format!(
            "the Authenticode signer is {:?}, not Microsoft Corporation",
            common_name.trim()
        ))
    }
}

/// Fail closed unless Windows trusts the embedded Authenticode signature and
/// its primary signer certificate names Microsoft Corporation.
fn verify_authenticode_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
        WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
        WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WinVerifyTrustEx,
    };

    let file = wide(path.as_os_str());
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut trust_data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe { WinVerifyTrustEx(std::ptr::null_mut(), &mut action, &mut trust_data) };
    let verification = if status != 0 {
        Err(format!(
            "Windows Authenticode verification failed (status 0x{:08X})",
            status as u32
        ))
    } else {
        unsafe { verify_microsoft_signer(trust_data.hWVTStateData) }
    };
    if !trust_data.hWVTStateData.is_null() {
        trust_data.dwStateAction = WTD_STATEACTION_CLOSE;
        let mut close_action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        unsafe {
            WinVerifyTrustEx(std::ptr::null_mut(), &mut close_action, &mut trust_data);
        }
    }
    verification
}

fn launch_installer_elevated(
    path: &Path,
    arguments: &str,
    working_directory: Option<&Path>,
    label: &str,
) -> Result<u32, SessionCommandError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = wide(OsStr::new("runas"));
    let file = wide(path.as_os_str());
    let parameters = wide(OsStr::new(arguments));
    let directory = working_directory.map(|path| wide(path.as_os_str()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: directory
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr()),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    let launched = unsafe { ShellExecuteExW(&mut info) };
    if launched == 0 {
        let error = unsafe { GetLastError() };
        if error == ERROR_CANCELLED {
            return Err(redist_error(
                "windows_prerequisite_cancelled",
                "Administrator permission was cancelled. Windows runtimes were not installed.",
                true,
            ));
        }
        return Err(redist_error(
            "windows_prerequisite_install_failed",
            format!("{label} setup could not start (Windows error {error})."),
            true,
        ));
    }
    if info.hProcess.is_null() {
        return Err(redist_error(
            "windows_prerequisite_install_failed",
            format!("{label} setup started without a process handle."),
            true,
        ));
    }
    let wait = unsafe { WaitForSingleObject(info.hProcess, INFINITE) };
    if wait != WAIT_OBJECT_0 {
        let error = unsafe { GetLastError() };
        unsafe {
            CloseHandle(info.hProcess);
        }
        return Err(redist_error(
            "windows_prerequisite_install_failed",
            format!("Waiting for {label} setup failed (Windows error {error})."),
            true,
        ));
    }
    let mut exit_code = 0_u32;
    let read = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
    let read_error = if read == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    unsafe {
        CloseHandle(info.hProcess);
    }
    if read == 0 {
        return Err(redist_error(
            "windows_prerequisite_install_failed",
            format!(
                "{label} setup finished, but its exit code could not be read (Windows error {read_error})."
            ),
            true,
        ));
    }
    Ok(exit_code)
}

struct ScratchDirectory {
    path: Option<PathBuf>,
}

impl ScratchDirectory {
    fn create(base: &Path, prefix: &str) -> std::io::Result<Self> {
        fs::create_dir_all(base)?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..32 {
            let counter = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "{prefix}-{}-{timestamp}-{counter}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self { path: Some(path) });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique scratch directory",
        ))
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("scratch directory is present until cleanup")
    }

    fn cleanup(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        };
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "scratch path is not a regular generated directory",
            ));
        }
        fs::remove_dir_all(path)
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "prerequisites.scratch_cleanup_failed",
                &[("error", detail.as_str())],
            );
        }
    }
}

fn with_scratch_directory<T>(
    base: &Path,
    operation: impl FnOnce(&Path) -> Result<T, SessionCommandError>,
) -> Result<T, SessionCommandError> {
    let mut scratch = ScratchDirectory::create(base, "directx-jun2010").map_err(|error| {
        redist_error(
            "windows_prerequisite_install_failed",
            format!("Could not create the DirectX setup scratch folder: {error}"),
            true,
        )
    })?;
    let result = operation(scratch.path());
    let cleanup = scratch.cleanup();
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => {
            let detail = cleanup_error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "prerequisites.scratch_cleanup_failed",
                &[("phase", "after_install_error"), ("error", detail.as_str())],
            );
            Err(error)
        }
        (Ok(_), Err(cleanup_error)) => Err(redist_error(
            "windows_prerequisite_install_failed",
            format!(
                "The DirectX setup finished, but its temporary files could not be cleaned: {cleanup_error}"
            ),
            true,
        )),
    }
}

fn directx_extraction_target_argument(scratch: &Path) -> Result<OsString, SessionCommandError> {
    if scratch
        .as_os_str()
        .encode_wide()
        .any(|unit| unit == u16::from(b'"') || unit < 0x20 || unit == 0x7f)
    {
        return Err(redist_error(
            "windows_prerequisite_install_failed",
            "The DirectX setup scratch path contains quote or control characters that cannot be passed safely to the extractor.",
            false,
        ));
    }
    let mut argument = OsString::from("/T:\"");
    argument.push(scratch.as_os_str());
    argument.push("\"");
    Ok(argument)
}

fn install_directx_from_verified_archive(
    outer_archive: &Path,
    scratch_base: &Path,
    definition: &PrerequisiteDefinition,
) -> Result<(), SessionCommandError> {
    with_scratch_directory(scratch_base, |scratch| {
        let target_argument = directx_extraction_target_argument(scratch)?;
        let extraction = Command::new(outer_archive)
            .arg("/Q")
            .raw_arg(target_argument)
            .arg("/C")
            .current_dir(scratch)
            .creation_flags(crate::CREATE_NO_WINDOW)
            .status()
            .map_err(|error| {
                redist_error(
                    "windows_prerequisite_install_failed",
                    format!("Could not start the DirectX extractor: {error}"),
                    true,
                )
            })?;
        if !extraction.success() {
            let code = extraction.code().unwrap_or(-1);
            return Err(redist_error(
                "windows_prerequisite_install_failed",
                format!("DirectX archive extraction failed (exit code {code})."),
                true,
            ));
        }
        let inner_setup = scratch.join("DXSETUP.exe");
        if !regular_file_exists(&inner_setup) {
            return Err(redist_error(
                "windows_prerequisite_verification_failed",
                "The verified DirectX archive did not extract a regular DXSETUP.exe and was not run.",
                true,
            ));
        }
        if let Err(reason) = verify_authenticode_signature(&inner_setup) {
            return Err(redist_error(
                "windows_prerequisite_verification_failed",
                format!(
                    "The extracted DirectX setup failed Microsoft Authenticode verification and was not run: {reason}"
                ),
                true,
            ));
        }
        let exit_code = launch_installer_elevated(
            &inner_setup,
            definition.arguments,
            Some(scratch),
            definition.name,
        )?;
        match classify_installer_exit(definition.kind, exit_code) {
            InstallExit::Success | InstallExit::SuccessRebootOptional => Ok(()),
            InstallExit::Failed(code) => Err(redist_error(
                "windows_prerequisite_install_failed",
                format!(
                    "{} setup failed (exit code {code}, 0x{code:08X}). You can try again.",
                    definition.name
                ),
                true,
            )),
        }
    })
}

fn prerequisite_cache_directory(root: &Path) -> PathBuf {
    LauncherLayout::new(root).windows_prerequisites_cache_dir()
}

fn prerequisite_temp_path(
    root: &Path,
    definition: &PrerequisiteDefinition,
) -> Result<PathBuf, SessionCommandError> {
    let directory = prerequisite_cache_directory(root);
    fs::create_dir_all(&directory).map_err(|error| {
        redist_error(
            "windows_prerequisite_download_failed",
            format!(
                "Could not create the Windows prerequisite cache folder for {}: {error}",
                definition.name
            ),
            true,
        )
    })?;
    let original = Path::new(definition.filename);
    let stem = original
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or(definition.filename);
    let extension = original
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("exe");
    let counter = PREREQUISITE_DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    Ok(directory.join(format!(
        "{stem}.openwf-{}-{timestamp}-{counter}.{extension}",
        std::process::id()
    )))
}

async fn download_prerequisite_with<D, Fut>(
    root: &Path,
    definition: &PrerequisiteDefinition,
    download: D,
) -> Result<PathBuf, SessionCommandError>
where
    D: FnOnce(DownloadRequest) -> Fut,
    Fut: Future<Output = Result<(), DownloadError>>,
{
    let destination = prerequisite_temp_path(root, definition)?;
    let request = DownloadRequest {
        url: definition.url.to_owned(),
        destination: destination.clone(),
        expected_size: None,
        expected_sha256: None,
    };
    match download(request).await {
        Ok(()) => Ok(destination),
        Err(error) => {
            if let Err(cleanup_error) = remove_generated_installer(&destination) {
                let detail = cleanup_error.to_string();
                crate::launcher_log::record_process(
                    "WARN",
                    "prerequisites.installer_cleanup_failed",
                    &[
                        ("path", destination.to_string_lossy().as_ref()),
                        ("error", detail.as_str()),
                    ],
                );
            }
            Err(redist_error(
                "windows_prerequisite_download_failed",
                format!(
                    "Could not download the Microsoft installer for {}: {}",
                    definition.name, error.message
                ),
                error.retryable,
            ))
        }
    }
}

async fn download_prerequisite(
    root: &Path,
    definition: &PrerequisiteDefinition,
) -> Result<PathBuf, SessionCommandError> {
    download_prerequisite_with(root, definition, |request| async move {
        download_with_host_allowlist(&request, None, |_| {}, is_allowed_microsoft_download_url)
            .await
            .map(|_| ())
    })
    .await
}

struct GeneratedInstaller {
    path: Option<PathBuf>,
}

impl GeneratedInstaller {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("generated installer path is present until cleanup")
    }

    fn cleanup(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        };
        remove_generated_installer(&path)
    }
}

impl Drop for GeneratedInstaller {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            let detail = error.to_string();
            crate::launcher_log::record_process(
                "WARN",
                "prerequisites.installer_cleanup_failed",
                &[("error", detail.as_str())],
            );
        }
    }
}

async fn install_downloaded_prerequisite(
    root: &Path,
    definition: PrerequisiteDefinition,
    installer: PathBuf,
) -> Result<(), SessionCommandError> {
    let mut installer = GeneratedInstaller::new(installer);
    let outcome = async {
        let verify_path = installer.path().to_path_buf();
        let verification =
            tokio::task::spawn_blocking(move || verify_authenticode_signature(&verify_path)).await;
        let verification = match verification {
            Ok(result) => result,
            Err(error) => Err(format!("signature verification task failed: {error}")),
        };
        if let Err(reason) = verification {
            return Err(redist_error(
                "windows_prerequisite_verification_failed",
                format!(
                    "The downloaded Microsoft installer for {} failed Authenticode verification and was not run: {reason}",
                    definition.name
                ),
                true,
            ));
        }
        match definition.kind {
            InstallerKind::VcRedist => {
                let install_path = installer.path().to_path_buf();
                let exit_code = tokio::task::spawn_blocking(move || {
                    launch_installer_elevated(
                        &install_path,
                        definition.arguments,
                        install_path.parent(),
                        definition.name,
                    )
                })
                .await
                .map_err(|error| {
                    redist_error(
                        "windows_prerequisite_install_failed",
                        format!(
                            "The {} setup worker stopped unexpectedly: {error}",
                            definition.name
                        ),
                        true,
                    )
                })??;
                match classify_installer_exit(definition.kind, exit_code) {
                    InstallExit::Success | InstallExit::SuccessRebootOptional => Ok(()),
                    InstallExit::Failed(code) => Err(redist_error(
                        "windows_prerequisite_install_failed",
                        format!(
                            "{} setup failed (exit code {code}, 0x{code:08X}). You can try again.",
                            definition.name
                        ),
                        true,
                    )),
                }
            }
            InstallerKind::DirectXJune2010 => {
                let outer_archive = installer.path().to_path_buf();
                let scratch_base = LauncherLayout::new(root)
                    .work_dir()
                    .join(DIRECTX_SCRATCH_BASE);
                let extraction = tokio::task::spawn_blocking(move || {
                    install_directx_from_verified_archive(
                        &outer_archive,
                        &scratch_base,
                        &definition,
                    )
                })
                .await;
                let _ = LauncherLayout::new(root).cleanup_empty_work();
                extraction
                .map_err(|error| {
                    redist_error(
                        "windows_prerequisite_install_failed",
                        format!(
                            "The {} setup worker stopped unexpectedly: {error}",
                            definition.name
                        ),
                        true,
                    )
                })?
            }
        }
    }
    .await;
    let installer_path = installer.path().to_path_buf();
    if let Err(error) = installer.cleanup() {
        let detail = error.to_string();
        crate::launcher_log::record_process(
            "WARN",
            "prerequisites.installer_cleanup_failed",
            &[
                ("path", installer_path.to_string_lossy().as_ref()),
                ("error", detail.as_str()),
            ],
        );
    }
    outcome
}

async fn install_prerequisite(
    root: &Path,
    definition: PrerequisiteDefinition,
) -> Result<(), SessionCommandError> {
    let installer = download_prerequisite(root, &definition).await?;
    install_downloaded_prerequisite(root, definition, installer).await
}

fn select_prerequisites_to_install(
    status: &WindowsPrerequisiteStatus,
    requested: Option<&[PrerequisiteId]>,
) -> Vec<PrerequisiteId> {
    let missing = status
        .missing
        .iter()
        .map(|missing| missing.id)
        .collect::<BTreeSet<_>>();
    let requested = requested.filter(|ids| !ids.is_empty());
    PrerequisiteId::ALL
        .into_iter()
        .filter(|id| {
            missing.contains(id)
                && requested
                    .as_ref()
                    .is_none_or(|requested| requested.contains(id))
        })
        .collect()
}

async fn install_required_prerequisites(
    root: &Path,
    jobs: &JobManager,
    sessions: &SessionManager,
    requested: Option<Vec<PrerequisiteId>>,
) -> Result<WindowsPrerequisiteStatus, SessionCommandError> {
    sessions.reap_exited_game().await;
    if jobs.has_active() {
        return Err(redist_error(
            "windows_prerequisite_jobs_active",
            "Wait for the active preparation, installation, or setup job to finish before installing Windows runtimes.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(redist_error(
            "windows_prerequisite_session_active",
            "Stop the running OpenWF session before installing Windows runtimes.",
            true,
        ));
    }
    let Ok(_maintenance_guard) = MAINTENANCE_LOCK.try_lock() else {
        return Err(redist_error(
            "windows_prerequisite_busy",
            "Another update, repair, or maintenance operation is already running. Wait for it to finish before installing Windows runtimes.",
            true,
        ));
    };
    if jobs.has_active() {
        return Err(redist_error(
            "windows_prerequisite_jobs_active",
            "Wait for the active preparation, installation, or setup job to finish before installing Windows runtimes.",
            true,
        ));
    }
    if sessions.is_occupied().await {
        return Err(redist_error(
            "windows_prerequisite_session_active",
            "Stop the running OpenWF session before installing Windows runtimes.",
            true,
        ));
    }

    let status_root = root.to_owned();
    let initial = tokio::task::spawn_blocking(move || check_windows_prerequisites_at(&status_root))
        .await
        .map_err(|error| {
            redist_error(
                "windows_prerequisite_check_failed",
                format!("The Windows runtime prerequisite scan stopped unexpectedly: {error}"),
                true,
            )
        })?;
    if initial.installed {
        return Ok(initial);
    }
    let selected = select_prerequisites_to_install(&initial, requested.as_deref());
    if selected.is_empty() {
        return Ok(initial);
    }

    for id in &selected {
        let definition = prerequisite_definition(*id);
        install_prerequisite(root, *definition).await?;
    }

    let final_root = root.to_owned();
    let final_status =
        tokio::task::spawn_blocking(move || check_windows_prerequisites_at(&final_root))
            .await
            .map_err(|error| {
                redist_error(
                    "windows_prerequisite_check_failed",
                    format!(
                        "The Windows runtime prerequisite recheck stopped unexpectedly: {error}"
                    ),
                    true,
                )
            })?;
    let still_missing = final_status
        .missing
        .iter()
        .filter(|missing| selected.contains(&missing.id))
        .collect::<Vec<_>>();
    if still_missing.is_empty() {
        Ok(final_status)
    } else {
        let details = still_missing
            .iter()
            .map(|missing| format!("{}: {}", missing.name, missing.missing_dlls.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        Err(redist_error(
            "windows_prerequisite_install_incomplete",
            format!(
                "Microsoft runtime setup finished, but these required files are still missing: {details}. Restart Windows and try again."
            ),
            true,
        ))
    }
}

async fn install_required_prerequisites_for_paths(
    paths: &AppPaths,
    jobs: &JobManager,
    sessions: &SessionManager,
    requested: Option<Vec<PrerequisiteId>>,
) -> Result<WindowsPrerequisiteStatus, SessionCommandError> {
    crate::session_service::ensure_configured(paths, "installing Windows runtime prerequisites")?;
    let root = paths.root();
    install_required_prerequisites(&root, jobs, sessions, requested).await
}

/// Download, Authenticode-verify, and install every missing Microsoft runtime
/// required by the base server and installed builds, or only the supplied
/// currently-missing prerequisite IDs. Runs under the launcher maintenance lock.
#[tauri::command]
pub async fn install_windows_prerequisites(
    prerequisite_ids: Option<Vec<PrerequisiteId>>,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<WindowsPrerequisiteStatus, SessionCommandError> {
    let requested = prerequisite_ids
        .as_ref()
        .map(|ids| format!("{ids:?}"))
        .unwrap_or_else(|| "all missing".to_owned());
    let result = install_required_prerequisites_for_paths(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        prerequisite_ids,
    )
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "install_windows_prerequisites",
            error,
            &[("requested_prerequisites", requested.as_str())],
        );
    }
    result
}

/// Backward-compatible command for the original single base-runtime installer.
#[tauri::command]
pub async fn install_vc_redist(
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<VcRedistStatus, SessionCommandError> {
    let result = install_required_prerequisites_for_paths(
        paths.inner().as_ref(),
        jobs.inner().as_ref(),
        sessions.inner().as_ref(),
        Some(vec![PrerequisiteId::Vc14X64]),
    )
    .await
    .map(|_| check_vc_redist_status());
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure("install_vc_redist", error, &[]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        BASE_X64_RUNTIME_DLLS, DownloadError, InstallExit, PREREQUISITE_DEFINITIONS,
        PeArchitecture, PrerequisiteId, VcRedistStatus, classify_installer_exit,
        detect_in_system_directory, directx_extraction_target_argument, download_prerequisite_with,
        evaluate_prerequisites, install_directx_from_verified_archive,
        install_downloaded_prerequisite, install_required_prerequisites_for_paths,
        is_allowed_microsoft_download_url, is_directx_june2010_runtime_dll,
        prerequisite_cache_directory, prerequisite_definition, prerequisite_for_dll,
        prerequisite_status_for_root, prerequisite_temp_path, remove_generated_installer,
        select_prerequisites_to_install, support_status_line, support_status_lines,
        verify_authenticode_signature, with_scratch_directory,
    };
    use crate::jobs::JobManager;
    use crate::pe_imports::synthetic_pe;
    use crate::session_service::{AppPaths, SessionManager};
    use reqwest::Url;
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    fn install_base(system32: &std::path::Path) {
        for dll in BASE_X64_RUNTIME_DLLS {
            fs::write(system32.join(dll), b"placeholder").unwrap();
        }
    }

    fn write_image(path: &std::path::Path, architecture: PeArchitecture, imports: &[&str]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, synthetic_pe(architecture, imports)).unwrap();
    }

    #[test]
    fn detects_all_required_runtime_dlls_in_a_synthetic_system_directory() {
        let root = tempdir().unwrap();
        install_base(root.path());
        let status = detect_in_system_directory(root.path());
        assert!(status.installed);
        assert!(status.missing_dlls.is_empty());
    }

    #[test]
    fn reports_exact_missing_runtime_dlls_in_stable_order() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("msvcp140.dll"), b"placeholder").unwrap();
        let status = detect_in_system_directory(root.path());
        assert!(!status.installed);
        assert_eq!(
            status.missing_dlls,
            vec!["vcruntime140.dll", "vcruntime140_1.dll"]
        );

        fs::create_dir(root.path().join("vcruntime140.dll")).unwrap();
        let still_missing = detect_in_system_directory(root.path());
        assert!(!still_missing.installed);
        assert_eq!(
            still_missing.missing_dlls,
            vec!["vcruntime140.dll", "vcruntime140_1.dll"]
        );
    }

    #[test]
    fn every_configured_download_stays_on_an_official_https_host() {
        for definition in PREREQUISITE_DEFINITIONS {
            assert!(
                is_allowed_microsoft_download_url(&Url::parse(definition.url).unwrap()),
                "configured URL rejected: {}",
                definition.url
            );
        }
        for allowed in [
            "https://aka.ms/vs/17/release/vc_redist.x64.exe",
            "https://aka.ms:443/vs/17/release/vc_redist.x64.exe",
            "https://download.visualstudio.microsoft.com/download/pr/abc/vc_redist.x64.exe",
            "https://download.microsoft.com/download/abc/vc_redist.x64.exe",
        ] {
            assert!(
                is_allowed_microsoft_download_url(&Url::parse(allowed).unwrap()),
                "expected allowed: {allowed}"
            );
        }
        for rejected in [
            "http://aka.ms/vs/17/release/vc_redist.x64.exe",
            "ftp://aka.ms/vs/17/release/vc_redist.x64.exe",
            "https://microsoft.com/vc_redist.x64.exe",
            "https://aka.ms.evil.example/vc_redist.x64.exe",
            "https://notaka.ms/vc_redist.x64.exe",
            "https://evil-microsoft.com/vc_redist.x64.exe",
            "https://download.microsoft.com.evil.example/vc_redist.x64.exe",
            "https://download.microsoft.com@evil.example/vc_redist.x64.exe",
            "https://aka.ms@evil.example/vc_redist.x64.exe",
            "https://user:pass@aka.ms/vc_redist.x64.exe",
            "https://download.microsoft.com:8443/vc_redist.x64.exe",
        ] {
            assert!(
                !is_allowed_microsoft_download_url(&Url::parse(rejected).unwrap()),
                "expected rejected: {rejected}"
            );
        }
    }

    #[test]
    fn classifies_vc_and_directx_installer_exit_codes() {
        for kind in [
            super::InstallerKind::VcRedist,
            super::InstallerKind::DirectXJune2010,
        ] {
            assert_eq!(classify_installer_exit(kind, 0), InstallExit::Success);
            assert_eq!(
                classify_installer_exit(kind, 3010),
                InstallExit::SuccessRebootOptional
            );
            assert_eq!(classify_installer_exit(kind, 1), InstallExit::Failed(1));
            assert_eq!(
                classify_installer_exit(kind, 1603),
                InstallExit::Failed(1603)
            );
        }
    }

    #[test]
    fn maps_imported_runtime_dlls_to_their_matching_architecture_packages() {
        assert_eq!(
            prerequisite_for_dll("MSVCP110.dll", PeArchitecture::X64),
            Some(PrerequisiteId::Vc11X64)
        );
        assert_eq!(
            prerequisite_for_dll("msvcr110.dll", PeArchitecture::X86),
            Some(PrerequisiteId::Vc11X86)
        );
        assert_eq!(
            prerequisite_for_dll("msvcp120.dll", PeArchitecture::X64),
            Some(PrerequisiteId::Vc12X64)
        );
        assert_eq!(
            prerequisite_for_dll("msvcr120.dll", PeArchitecture::X86),
            Some(PrerequisiteId::Vc12X86)
        );
        assert_eq!(
            prerequisite_for_dll("msvcp100.dll", PeArchitecture::X64),
            Some(PrerequisiteId::Vc10X64)
        );
        assert_eq!(
            prerequisite_for_dll("msvcr100.dll", PeArchitecture::X86),
            Some(PrerequisiteId::Vc10X86)
        );
        assert_eq!(
            prerequisite_for_dll("vcruntime140.dll", PeArchitecture::X64),
            Some(PrerequisiteId::Vc14X64)
        );
        assert_eq!(
            prerequisite_for_dll("vcruntime140_1.dll", PeArchitecture::X86),
            None
        );
        assert_eq!(
            prerequisite_for_dll("msvcp140.dll", PeArchitecture::X86),
            Some(PrerequisiteId::Vc14X86)
        );
        for dll in [
            "d3dx9_43.dll",
            "d3dx10_43.dll",
            "d3dx11_43.dll",
            "d3dcompiler_43.dll",
            "xinput1_3.dll",
            "xaudio2_7.dll",
            "xapofx1_5.dll",
            "x3daudio1_7.dll",
            "xactengine3_7.dll",
            "d3dcsx_43.dll",
        ] {
            assert!(
                is_directx_june2010_runtime_dll(dll),
                "expected DirectX runtime DLL: {dll}"
            );
            assert_eq!(
                prerequisite_for_dll(dll, PeArchitecture::X64),
                Some(PrerequisiteId::DirectXJune2010)
            );
        }
        for dll in [
            "d3d11.dll",
            "d3d9.dll",
            "d3dx9_99.dll",
            "xinput1_4.dll",
            "xaudio2_8.dll",
            "kernel32.dll",
            "api-ms-win-crt-runtime-l1-1-0.dll",
            "foo140.dll",
        ] {
            assert_eq!(
                prerequisite_for_dll(dll, PeArchitecture::X64),
                None,
                "unexpected mapping for {dll}"
            );
        }
    }

    #[test]
    fn base_runtime_is_always_required_without_any_installed_builds() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        fs::create_dir_all(root.path().join("Games")).unwrap();
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(!status.installed);
        assert_eq!(status.missing.len(), 1);
        assert_eq!(status.missing[0].id, PrerequisiteId::Vc14X64);
        assert_eq!(status.missing[0].missing_dlls, BASE_X64_RUNTIME_DLLS);
        assert_eq!(status.missing[0].needed_by, ["OpenWF server"]);
        assert!(status.builds.is_empty());

        install_base(system32.path());
        let satisfied = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(satisfied.installed);
        assert!(satisfied.missing.is_empty());
    }

    #[test]
    fn needs_setup_checks_only_the_base_runtime_and_never_scans_the_unconfigured_root() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        write_image(
            &root
                .path()
                .join("Games/not-configured-yet/Warframe.x64.exe"),
            PeArchitecture::X64,
            &["MSVCP110.dll", "MSVCR110.dll"],
        );

        let setup_status =
            prerequisite_status_for_root(root.path(), true, system32.path(), syswow64.path());
        assert!(setup_status.installed);
        assert!(setup_status.missing.is_empty());
        assert!(setup_status.builds.is_empty());
        assert!(setup_status.scan_warnings.is_empty());

        let configured_status =
            prerequisite_status_for_root(root.path(), false, system32.path(), syswow64.path());
        assert!(!configured_status.installed);
        assert_eq!(configured_status.builds.len(), 1);
        assert_eq!(configured_status.missing[0].id, PrerequisiteId::Vc11X64);
    }

    #[test]
    fn scans_x64_executable_and_determines_exact_build_missing_packages() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        let build = root.path().join("Games/steam-16");
        write_image(
            &build.join("Warframe.x64.exe"),
            PeArchitecture::X64,
            &[
                "KERNEL32.dll",
                "MSVCP110.dll",
                "MSVCR110.dll",
                "XInput1_3.dll",
            ],
        );
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(!status.installed);
        assert_eq!(
            status
                .missing
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![PrerequisiteId::Vc11X64, PrerequisiteId::DirectXJune2010]
        );
        let vc11 = &status.missing[0];
        assert_eq!(vc11.missing_dlls, ["msvcp110.dll", "msvcr110.dll"]);
        assert_eq!(vc11.needed_by, ["steam-16"]);
        let directx = &status.missing[1];
        assert_eq!(directx.missing_dlls, ["xinput1_3.dll"]);
        assert_eq!(status.builds.len(), 1);
        assert_eq!(status.builds[0].instance_id, "steam-16");
        assert_eq!(status.builds[0].architecture.as_deref(), Some("x64"));
        assert_eq!(
            status.builds[0].missing_prerequisite_ids,
            [PrerequisiteId::Vc11X64, PrerequisiteId::DirectXJune2010]
        );
    }

    #[test]
    fn routes_x86_imports_to_syswow64_and_does_not_use_system32_for_x86() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        let build = root.path().join("Games/legacy-16");
        write_image(
            &build.join("Warframe.exe"),
            PeArchitecture::X86,
            &["MSVCP110.dll", "MSVCR110.dll", "XInput1_3.dll"],
        );
        let missing_both =
            evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert_eq!(
            missing_both
                .missing
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![PrerequisiteId::Vc11X86, PrerequisiteId::DirectXJune2010]
        );
        assert_eq!(missing_both.builds[0].architecture.as_deref(), Some("x86"));

        // x64 system files do not satisfy an x86 executable.
        for dll in ["msvcp110.dll", "msvcr110.dll", "xinput1_3.dll"] {
            fs::write(system32.path().join(dll), b"wrong architecture").unwrap();
        }
        let still_missing =
            evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert_eq!(still_missing.missing.len(), 2);

        for dll in ["msvcp110.dll", "msvcr110.dll", "xinput1_3.dll"] {
            fs::write(syswow64.path().join(dll), b"x86 runtime").unwrap();
        }
        let installed = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(installed.installed);
    }

    #[test]
    fn an_adjacent_game_root_dll_satisfies_an_import_even_when_system_dirs_are_missing() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        let build = root.path().join("Games/local-runtime");
        write_image(
            &build.join("Warframe.x64.exe"),
            PeArchitecture::X64,
            &["MSVCP110.dll", "MSVCR110.dll", "XInput1_3.dll"],
        );
        for dll in ["msvcp110.dll", "msvcr110.dll", "xinput1_3.dll"] {
            fs::write(build.join(dll), b"local redistributable copy").unwrap();
        }
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(status.installed);

        // A directory with the right name is not a DLL file.
        fs::remove_file(build.join("xinput1_3.dll")).unwrap();
        fs::create_dir(build.join("xinput1_3.dll")).unwrap();
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(!status.installed);
        assert_eq!(status.missing[0].id, PrerequisiteId::DirectXJune2010);
    }

    #[test]
    fn scans_top_level_game_dlls_and_only_top_level_tools_files() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        let build = root.path().join("Games/build-with-tools");
        write_image(
            &build.join("Warframe.x64.exe"),
            PeArchitecture::X64,
            &["KERNEL32.dll"],
        );
        write_image(
            &build.join("helper.dll"),
            PeArchitecture::X64,
            &["MSVCP100.dll", "MSVCR100.dll"],
        );
        write_image(
            &build.join("Tools/Launcher.exe"),
            PeArchitecture::X86,
            &["MSVCP120.dll", "MSVCR120.dll"],
        );
        write_image(
            &build.join("Tools/Nested/Ignored.exe"),
            PeArchitecture::X64,
            &["MSVCP110.dll", "MSVCR110.dll"],
        );
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert_eq!(
            status
                .missing
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![PrerequisiteId::Vc12X86, PrerequisiteId::Vc10X64]
        );
    }

    #[test]
    fn base_runtime_blocks_every_build_and_combines_needed_by_labels() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        fs::create_dir_all(system32.path().join("System32")).unwrap();
        let build = root.path().join("Games/steam-16");
        write_image(
            &build.join("Warframe.x64.exe"),
            PeArchitecture::X64,
            &["MSVCP110.dll", "MSVCR110.dll"],
        );
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert_eq!(status.missing[0].id, PrerequisiteId::Vc14X64);
        assert_eq!(status.missing[0].needed_by, ["OpenWF server", "steam-16"]);
        assert!(
            status.builds[0]
                .missing_prerequisite_ids
                .contains(&PrerequisiteId::Vc14X64)
        );
        assert_eq!(
            status.builds[0].missing_prerequisite_ids,
            [PrerequisiteId::Vc14X64, PrerequisiteId::Vc11X64]
        );
    }

    #[test]
    fn target_instance_filter_only_requires_the_launch_target() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        write_image(
            &root.path().join("Games/build-a/Warframe.x64.exe"),
            PeArchitecture::X64,
            &["MSVCP110.dll", "MSVCR110.dll"],
        );
        write_image(
            &root.path().join("Games/build-b/Warframe.x86.exe"),
            PeArchitecture::X64,
            &[],
        );
        write_image(
            &root.path().join("Games/build-b/Warframe.exe"),
            PeArchitecture::X86,
            &["MSVCP120.dll", "MSVCR120.dll"],
        );
        let status = evaluate_prerequisites(
            root.path(),
            system32.path(),
            syswow64.path(),
            Some("build-a"),
        );
        assert_eq!(status.builds.len(), 1);
        assert_eq!(status.builds[0].instance_id, "build-a");
        assert_eq!(
            status
                .missing
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [PrerequisiteId::Vc11X64]
        );
    }

    #[test]
    fn malformed_pe_files_produce_scan_warnings_without_panicking() {
        let root = tempdir().unwrap();
        let system32 = tempdir().unwrap();
        let syswow64 = tempdir().unwrap();
        install_base(system32.path());
        let build = root.path().join("Games/broken");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("Warframe.x64.exe"), b"not a PE").unwrap();
        let status = evaluate_prerequisites(root.path(), system32.path(), syswow64.path(), None);
        assert!(status.installed);
        assert_eq!(status.builds[0].architecture, None);
        assert!(!status.scan_warnings.is_empty());
    }

    #[test]
    fn scratch_directories_are_removed_for_success_and_failure_paths() {
        let base = tempdir().unwrap();
        let mut success_path = None;
        let value = with_scratch_directory(base.path(), |scratch| {
            fs::write(scratch.join("extracted.bin"), b"bytes").unwrap();
            success_path = Some(scratch.to_owned());
            Ok(7_u32)
        })
        .unwrap();
        assert_eq!(value, 7);
        assert!(!success_path.unwrap().exists());

        let mut failure_path = None;
        let failure: Result<(), crate::session_service::SessionCommandError> =
            with_scratch_directory(base.path(), |scratch| {
                fs::write(scratch.join("partial.bin"), b"bytes").unwrap();
                failure_path = Some(scratch.to_owned());
                Err(crate::session_service::SessionCommandError::new(
                    "test_failure",
                    "synthetic failure",
                    true,
                ))
            });
        assert_eq!(failure.unwrap_err().code, "test_failure");
        assert!(!failure_path.unwrap().exists());
    }

    #[test]
    fn failed_directx_extraction_still_removes_its_fresh_scratch_directory() {
        let base = tempdir().unwrap();
        let scratch_base = base
            .path()
            .join("Launcher/cache")
            .join("windows-prerequisite-scratch");
        let missing_archive = base.path().join("missing-directx.exe");
        let definition = *prerequisite_definition(PrerequisiteId::DirectXJune2010);
        let error =
            install_directx_from_verified_archive(&missing_archive, &scratch_base, &definition)
                .unwrap_err();
        assert_eq!(error.code, "windows_prerequisite_install_failed");
        assert!(scratch_base.is_dir());
        assert_eq!(fs::read_dir(&scratch_base).unwrap().count(), 0);
    }

    #[test]
    fn directx_raw_target_argument_quotes_spaces_and_rejects_unsafe_paths() {
        assert_eq!(
            directx_extraction_target_argument(Path::new(
                r"C:\Program Files\OpenWF\cache\windows-prerequisite-scratch\directx-jun2010-1"
            ))
            .unwrap(),
            OsString::from(
                "/T:\"C:\\Program Files\\OpenWF\\cache\\windows-prerequisite-scratch\\directx-jun2010-1\""
            )
        );
        for unsafe_path in [
            "C:\\bad\"path",
            "C:\\bad\npath",
            "C:\\bad\rpath",
            "C:\\bad\x1fpath",
            "C:\\bad\x7fpath",
            "C:\\bad\0path",
        ] {
            let error = directx_extraction_target_argument(Path::new(unsafe_path)).unwrap_err();
            assert_eq!(error.code, "windows_prerequisite_install_failed");
            assert!(!error.retryable);
        }
    }

    #[test]
    fn only_requested_currently_missing_prerequisites_are_selected() {
        let status = super::WindowsPrerequisiteStatus {
            installed: false,
            missing: vec![
                super::MissingPrerequisite {
                    id: PrerequisiteId::Vc11X64,
                    name: "Visual C++ 2012 (x64)".to_owned(),
                    missing_dlls: vec!["msvcp110.dll".to_owned()],
                    needed_by: vec!["16.0.2".to_owned()],
                },
                super::MissingPrerequisite {
                    id: PrerequisiteId::DirectXJune2010,
                    name: "DirectX End-User Runtime (June 2010)".to_owned(),
                    missing_dlls: vec!["xinput1_3.dll".to_owned()],
                    needed_by: vec!["16.0.2".to_owned()],
                },
            ],
            builds: Vec::new(),
            scan_warnings: Vec::new(),
        };
        assert_eq!(
            select_prerequisites_to_install(&status, None),
            [PrerequisiteId::Vc11X64, PrerequisiteId::DirectXJune2010]
        );
        assert_eq!(
            select_prerequisites_to_install(&status, Some(&[])),
            [PrerequisiteId::Vc11X64, PrerequisiteId::DirectXJune2010]
        );
        assert_eq!(
            select_prerequisites_to_install(&status, Some(&[PrerequisiteId::DirectXJune2010])),
            [PrerequisiteId::DirectXJune2010]
        );
        assert!(
            select_prerequisites_to_install(&status, Some(&[PrerequisiteId::Vc14X64])).is_empty()
        );
    }

    #[test]
    fn package_definitions_cover_every_prerequisite_id_in_stable_order() {
        assert_eq!(
            PREREQUISITE_DEFINITIONS
                .iter()
                .map(|definition| definition.id)
                .collect::<Vec<_>>(),
            PrerequisiteId::ALL
        );
        for id in PrerequisiteId::ALL {
            let definition = prerequisite_definition(id);
            assert_eq!(definition.id, id);
            assert!(!definition.name.is_empty());
            assert!(!definition.arguments.is_empty());
        }
        for id in [
            PrerequisiteId::Vc14X64,
            PrerequisiteId::Vc14X86,
            PrerequisiteId::Vc12X64,
            PrerequisiteId::Vc12X86,
            PrerequisiteId::Vc11X64,
            PrerequisiteId::Vc11X86,
        ] {
            assert_eq!(
                prerequisite_definition(id).arguments,
                "/install /passive /norestart"
            );
        }
        for id in [PrerequisiteId::Vc10X64, PrerequisiteId::Vc10X86] {
            assert_eq!(prerequisite_definition(id).arguments, "/passive /norestart");
        }
        assert_eq!(
            prerequisite_definition(PrerequisiteId::DirectXJune2010).arguments,
            "/silent"
        );
    }

    #[test]
    fn support_status_uses_the_expected_installed_and_missing_labels() {
        assert_eq!(
            support_status_line(&VcRedistStatus {
                installed: true,
                missing_dlls: Vec::new(),
            }),
            "Visual C++ x64 runtime: installed"
        );
        assert_eq!(
            support_status_line(&VcRedistStatus {
                installed: false,
                missing_dlls: vec!["vcruntime140.dll".to_owned(), "msvcp140.dll".to_owned(),],
            }),
            "Visual C++ x64 runtime: missing (vcruntime140.dll, msvcp140.dll)"
        );
        let base = VcRedistStatus {
            installed: true,
            missing_dlls: Vec::new(),
        };
        let status = super::WindowsPrerequisiteStatus {
            installed: false,
            missing: vec![super::MissingPrerequisite {
                id: PrerequisiteId::Vc11X64,
                name: "Visual C++ 2012 (x64)".to_owned(),
                missing_dlls: vec!["msvcp110.dll".to_owned(), "msvcr110.dll".to_owned()],
                needed_by: vec!["16.0.2".to_owned()],
            }],
            builds: Vec::new(),
            scan_warnings: Vec::new(),
        };
        let lines = support_status_lines(&base, &status);
        assert_eq!(lines[0], "Visual C++ x64 runtime: installed");
        assert!(lines[1].contains("Visual C++ 2012 (x64)"));
        assert!(lines[1].contains("msvcp110.dll, msvcr110.dll"));
        assert!(lines[1].contains("16.0.2"));
    }

    #[test]
    fn rejects_an_unsigned_installer_candidate() {
        let root = tempdir().unwrap();
        let candidate = root.path().join("unsigned.exe");
        fs::write(&candidate, b"not a signed Windows executable").unwrap();
        assert!(verify_authenticode_signature(&candidate).is_err());
    }

    #[tokio::test]
    async fn prerequisite_downloads_use_unique_tool_cache_temps_and_clean_failures() {
        let root = tempdir().unwrap();
        let definition = prerequisite_definition(PrerequisiteId::Vc14X64);
        let failed = download_prerequisite_with(root.path(), definition, |request| async move {
            fs::write(
                &request.destination,
                b"partial bytes from a previous update",
            )
            .unwrap();
            Err(DownloadError {
                code: "download_network",
                message: "synthetic download failure".to_owned(),
                retryable: true,
            })
        })
        .await
        .expect_err("download failure is reported");
        assert_eq!(failed.code, "windows_prerequisite_download_failed");
        let directory = prerequisite_cache_directory(root.path());
        assert_eq!(
            fs::read_dir(&directory).unwrap().count(),
            0,
            "failed download must remove its per-attempt temp file"
        );
        assert!(
            fs::read_dir(root.path().join("Launcher/cache"))
                .unwrap()
                .flatten()
                .all(|entry| entry.path().is_dir()),
            "prerequisite downloads must never create temp files in the cache root"
        );

        let first = download_prerequisite_with(root.path(), definition, |request| async move {
            fs::write(&request.destination, b"signed installer bytes").unwrap();
            Ok(())
        })
        .await
        .expect("synthetic download succeeds");
        let second = download_prerequisite_with(root.path(), definition, |request| async move {
            fs::write(&request.destination, b"signed installer bytes").unwrap();
            Ok(())
        })
        .await
        .expect("second synthetic download succeeds");
        assert_eq!(first.parent(), Some(directory.as_path()));
        assert_eq!(second.parent(), Some(directory.as_path()));
        assert_ne!(first, second, "every attempt gets a unique temp filename");
        let name = first.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("vc_redist.x64.openwf-"));
        assert!(name.ends_with(".exe"));
        remove_generated_installer(&first).unwrap();
        remove_generated_installer(&second).unwrap();
    }

    #[tokio::test]
    async fn verification_failure_removes_the_downloaded_prerequisite_temp() {
        let root = tempdir().unwrap();
        let definition = prerequisite_definition(PrerequisiteId::Vc14X64);
        let candidate = prerequisite_temp_path(root.path(), definition).unwrap();
        fs::write(&candidate, b"not a signed Windows executable").unwrap();
        let error = install_downloaded_prerequisite(root.path(), *definition, candidate.clone())
            .await
            .expect_err("unsigned download fails verification");
        assert_eq!(error.code, "windows_prerequisite_verification_failed");
        assert!(
            !candidate.exists(),
            "verification failure must remove the downloaded temp installer"
        );
    }

    #[tokio::test]
    async fn unconfigured_root_refuses_prerequisite_install_before_any_download() {
        let root = tempdir().unwrap();
        let paths = AppPaths::new(root.path().to_path_buf(), true);
        let jobs = JobManager::new();
        let sessions = SessionManager::new();
        let error = install_required_prerequisites_for_paths(
            &paths,
            &jobs,
            &sessions,
            Some(vec![PrerequisiteId::Vc14X64]),
        )
        .await
        .expect_err("unconfigured root must be refused");
        assert_eq!(error.code, "runtime_not_ready");
        assert!(!root.path().join("Launcher/cache").exists());
    }
}
