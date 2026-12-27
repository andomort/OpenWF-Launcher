//! Read-only Windows Firewall inspection for the bundled Node.js runtime and
//! one explicitly confirmed elevated rule repair.
//!
//! Read-only inspection uses hidden Windows PowerShell
//! (`Get-NetFirewallRule -Direction Inbound -Enabled True` paired with
//! `Get-NetFirewallApplicationFilter`) so rule fields stay English on every
//! Windows UI language. Localized `netsh ... show rule verbose` output is only
//! a fallback when PowerShell is unavailable. Only the "Allow Node.js
//! (Private & Public)" action requests UAC, and it re-validates the
//! launcher-owned `node.exe` path before constructing the fixed
//! delete-then-add netsh sequence.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde::Serialize;
use tauri::State;
use thiserror::Error;

use crate::layout::LauncherLayout;
use crate::session_service::{AppPaths, SessionCommandError, ensure_configured};

const NODE_FIREWALL_RULE_NAME: &str = "OpenWF-Launcher Node.js";
const ELEVATED_COMMAND_TIMEOUT_MS: u32 = 120_000;
const SUMMARY_DETAIL_LIMIT: usize = 240;
/// Constant script with no interpolated user input. Emits UTF-8 tab-separated
/// `Profile`, `Action`, and `Program` values for enabled inbound rules that
/// have an application filter.
const FIREWALL_QUERY_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$filtersByRule = @{}
foreach ($filter in @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue)) {
    $id = [string]$filter.InstanceID
    if (-not $filtersByRule.ContainsKey($id)) { $filtersByRule[$id] = [System.Collections.ArrayList]::new() }
    [void]$filtersByRule[$id].Add($filter)
}
foreach ($rule in @(Get-NetFirewallRule -Direction Inbound -Enabled True -ErrorAction SilentlyContinue)) {
    $id = [string]$rule.InstanceID
    if (-not $filtersByRule.ContainsKey($id)) { continue }
    $profile = [string]$rule.Profile
    $action = [string]$rule.Action
    foreach ($filter in $filtersByRule[$id]) {
        $program = [string]$filter.Program
        if ([string]::IsNullOrEmpty($program)) { continue }
        [Console]::Out.WriteLine($profile + "`t" + $action + "`t" + $program)
    }
}
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeFirewallStatus {
    pub runtime_installed: bool,
    pub node_path: String,
    pub private_allowed: bool,
    pub public_allowed: bool,
    pub has_block_rule: bool,
    pub checked: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum FirewallError {
    #[error("Install the OpenWF runtime before allowing Node.js through Windows Firewall.")]
    NodeNotInstalled,
    #[error("The Node.js runtime path is not safe for a Windows Firewall rule: {0}.")]
    UnsafeNodePath(String),
    #[error("Windows Firewall could not be started: {0}")]
    ElevationStart(String),
    #[error("Windows Firewall access was cancelled. No firewall rule was changed.")]
    ElevationCancelled,
    #[error(
        "Windows Firewall could not apply the Node.js rule (exit code {0}). Try again or check Windows Firewall settings."
    )]
    RuleCommandFailed(u32),
}

impl FirewallError {
    fn code(&self) -> &'static str {
        match self {
            Self::NodeNotInstalled => "firewall_node_missing",
            Self::UnsafeNodePath(_) => "firewall_node_unsafe",
            Self::ElevationStart(_) => "firewall_elevation_failed",
            Self::ElevationCancelled => "firewall_elevation_cancelled",
            Self::RuleCommandFailed(_) => "firewall_rule_failed",
        }
    }

    fn retryable(&self) -> bool {
        matches!(
            self,
            Self::ElevationStart(_) | Self::ElevationCancelled | Self::RuleCommandFailed(_)
        )
    }
}

fn firewall_error_to_command(error: FirewallError) -> SessionCommandError {
    SessionCommandError::new(error.code(), error.to_string(), error.retryable())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProfileFlags {
    private: bool,
    public: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FirewallRuleEvaluation {
    private_allowed: bool,
    public_allowed: bool,
    has_block_rule: bool,
}

#[derive(Debug, Default)]
struct ParsedRule {
    program: Option<String>,
    enabled: Option<String>,
    direction: Option<String>,
    profiles: Option<String>,
    action: Option<String>,
}

#[derive(Debug, Default)]
struct RuleAccumulator {
    private_allow: bool,
    public_allow: bool,
    private_block: bool,
    public_block: bool,
    has_block_rule: bool,
}

impl RuleAccumulator {
    fn evaluation(&self) -> FirewallRuleEvaluation {
        FirewallRuleEvaluation {
            private_allowed: self.private_allow && !self.private_block,
            public_allowed: self.public_allow && !self.public_block,
            has_block_rule: self.has_block_rule,
        }
    }
}

fn environment_system_root() -> String {
    std::env::var("SystemRoot")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_owned())
}

fn environment_system_drive() -> String {
    std::env::var("SystemDrive")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "C:".to_owned())
}

fn replace_ignore_ascii_case(value: &str, needle: &str, replacement: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut result = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some(offset) = lower[cursor..].find(&needle_lower) {
        let start = cursor + offset;
        result.push_str(&value[cursor..start]);
        result.push_str(replacement);
        cursor = start + needle.len();
    }
    result.push_str(&value[cursor..]);
    result
}

/// Compare Windows paths as text: expand `%SystemRoot%`/`%SystemDrive%`, use
/// backslashes, collapse repeated separators, strip `\\?\`, and fold ASCII case.
fn normalize_program_path(raw: &str, system_root: &str, system_drive: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let expanded = replace_ignore_ascii_case(trimmed, "%SystemRoot%", system_root);
    let expanded = replace_ignore_ascii_case(&expanded, "%SystemDrive%", system_drive);
    let replaced = expanded.replace('/', "\\");
    let without_prefix = replaced.strip_prefix(r"\\?\").unwrap_or(&replaced);
    let mut normalized = String::with_capacity(without_prefix.len());
    let mut last_was_separator = false;
    for character in without_prefix.chars() {
        if character == '\\' {
            if last_was_separator {
                continue;
            }
            last_was_separator = true;
        } else {
            last_was_separator = false;
        }
        normalized.push(character.to_ascii_lowercase());
    }
    normalized.trim_end_matches('\\').to_owned()
}

fn parse_profiles(value: &str) -> ProfileFlags {
    let mut flags = ProfileFlags::default();
    for part in value.split([',', ';']) {
        let profile = part.trim();
        if profile.eq_ignore_ascii_case("any") || profile.eq_ignore_ascii_case("all") {
            return ProfileFlags {
                private: true,
                public: true,
            };
        }
        if profile.eq_ignore_ascii_case("private") {
            flags.private = true;
        } else if profile.eq_ignore_ascii_case("public") {
            flags.public = true;
        }
    }
    flags
}

fn apply_rule(
    rule: ParsedRule,
    normalized_node: &str,
    system_root: &str,
    system_drive: &str,
    accumulator: &mut RuleAccumulator,
) {
    if !rule
        .enabled
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("yes"))
    {
        return;
    }
    if !rule
        .direction
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("in"))
    {
        return;
    }
    let Some(program) = rule.program.as_deref() else {
        return;
    };
    if normalize_program_path(program, system_root, system_drive) != normalized_node {
        return;
    }
    let profiles = parse_profiles(rule.profiles.as_deref().unwrap_or_default());
    let action = rule.action.as_deref().unwrap_or_default().trim();
    if action.eq_ignore_ascii_case("block") {
        accumulator.has_block_rule = true;
        accumulator.private_block |= profiles.private;
        accumulator.public_block |= profiles.public;
    } else if action.eq_ignore_ascii_case("allow") {
        accumulator.private_allow |= profiles.private;
        accumulator.public_allow |= profiles.public;
    }
}

/// Evaluate verbose `netsh advfirewall firewall show rule name=all verbose`
/// output for one exact `node.exe` path. Explicit enabled inbound Block rules
/// override matching Allow rules on the profiles they cover.
fn evaluate_netsh_rules_with_environment(
    output: &str,
    node_exe: &Path,
    system_root: &str,
    system_drive: &str,
) -> FirewallRuleEvaluation {
    let node_path = node_exe.to_string_lossy();
    let normalized_node = normalize_program_path(&node_path, system_root, system_drive);
    let mut accumulator = RuleAccumulator::default();
    let mut current: Option<ParsedRule> = None;
    for raw_line in output.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if let Some(rule) = current.take() {
                apply_rule(
                    rule,
                    &normalized_node,
                    system_root,
                    system_drive,
                    &mut accumulator,
                );
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if key == "rule name" {
            if let Some(rule) = current.take() {
                apply_rule(
                    rule,
                    &normalized_node,
                    system_root,
                    system_drive,
                    &mut accumulator,
                );
            }
            current = Some(ParsedRule::default());
            continue;
        }
        let Some(rule) = current.as_mut() else {
            continue;
        };
        match key.as_str() {
            "program" => rule.program = Some(value.to_owned()),
            "enabled" => rule.enabled = Some(value.to_owned()),
            "direction" => rule.direction = Some(value.to_owned()),
            "profiles" => rule.profiles = Some(value.to_owned()),
            "action" => rule.action = Some(value.to_owned()),
            _ => {}
        }
    }
    if let Some(rule) = current.take() {
        apply_rule(
            rule,
            &normalized_node,
            system_root,
            system_drive,
            &mut accumulator,
        );
    }
    accumulator.evaluation()
}

/// Evaluate the invariant tab-separated `Profile`, `Action`, `Program` rows
/// emitted by `FIREWALL_QUERY_SCRIPT`. The PowerShell query already filters to
/// enabled inbound rules; explicit Block rows still override matching Allow
/// rows on the profiles they cover.
fn evaluate_invariant_rules_with_environment(
    output: &str,
    node_exe: &Path,
    system_root: &str,
    system_drive: &str,
) -> FirewallRuleEvaluation {
    let node_path = node_exe.to_string_lossy();
    let normalized_node = normalize_program_path(&node_path, system_root, system_drive);
    let mut accumulator = RuleAccumulator::default();
    for raw_line in output.trim_start_matches('\u{feff}').lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, '\t');
        let (Some(profiles), Some(action), Some(program)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if profiles.trim().is_empty() || action.trim().is_empty() || program.trim().is_empty() {
            continue;
        }
        apply_rule(
            ParsedRule {
                program: Some(program.to_owned()),
                enabled: Some("Yes".to_owned()),
                direction: Some("In".to_owned()),
                profiles: Some(profiles.to_owned()),
                action: Some(action.to_owned()),
            },
            &normalized_node,
            system_root,
            system_drive,
            &mut accumulator,
        );
    }
    accumulator.evaluation()
}

fn allowed_summary(evaluation: &FirewallRuleEvaluation) -> String {
    if evaluation.has_block_rule && !evaluation.private_allowed && !evaluation.public_allowed {
        "Node.js is blocked by an enabled inbound Windows Firewall rule.".to_owned()
    } else if evaluation.has_block_rule {
        "An enabled inbound Block rule is present for Node.js.".to_owned()
    } else if evaluation.private_allowed && evaluation.public_allowed {
        "Node.js is allowed on Private and Public networks.".to_owned()
    } else if evaluation.private_allowed {
        "Node.js is allowed on Private networks only; Public is not allowed.".to_owned()
    } else if evaluation.public_allowed {
        "Node.js is allowed on Public networks only; Private is not allowed.".to_owned()
    } else {
        "Node.js is not allowed on Private or Public networks.".to_owned()
    }
}

fn sanitize_single_line(value: &str) -> String {
    let compact = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() > SUMMARY_DETAIL_LIMIT {
        let mut truncated: String = compact.chars().take(SUMMARY_DETAIL_LIMIT).collect();
        truncated.push('…');
        truncated
    } else {
        compact
    }
}

fn is_regular_non_reparse_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata)
        }
        Err(_) => false,
    }
}

fn system32_directory() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32")
}

fn hidden_std_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    command
}

#[cfg(windows)]
fn show_invariant_firewall_rules() -> Result<String, String> {
    let powershell = system32_directory()
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if !powershell.is_file() {
        return Err(format!("{} was not found", powershell.display()));
    }
    let output = hidden_std_command(&powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            FIREWALL_QUERY_SCRIPT,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("could not run Windows PowerShell: {error}"))?;
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let stderr = sanitize_single_line(&String::from_utf8_lossy(&output.stderr));
        return Err(if stderr.is_empty() {
            format!("Windows PowerShell exited with code {code}")
        } else {
            format!("Windows PowerShell exited with code {code}: {stderr}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(windows))]
fn show_invariant_firewall_rules() -> Result<String, String> {
    Err("Windows PowerShell is only available on Windows".to_owned())
}

/// Localized verbose netsh output, kept as a fallback only when the invariant
/// PowerShell query is unavailable.
#[cfg(windows)]
fn show_all_firewall_rules() -> Result<String, String> {
    let netsh = system32_directory().join("netsh.exe");
    let output = hidden_std_command(&netsh)
        .args([
            "advfirewall",
            "firewall",
            "show",
            "rule",
            "name=all",
            "verbose",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("could not run netsh: {error}"))?;
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        let stderr = sanitize_single_line(&String::from_utf8_lossy(&output.stderr));
        return Err(if stderr.is_empty() {
            format!("netsh exited with code {code}")
        } else {
            format!("netsh exited with code {code}: {stderr}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(windows))]
fn show_all_firewall_rules() -> Result<String, String> {
    Err("Windows Firewall is only available on Windows".to_owned())
}

/// Read-only firewall status for the bundled Node.js executable. Never
/// requests elevation; a PowerShell query failure falls back to netsh, and
/// only when both are unavailable is an unavailable summary reported.
pub fn check_node_firewall_status_for_root(root: &Path) -> NodeFirewallStatus {
    let node = LauncherLayout::new(root).node_exe();
    let node_path = node.to_string_lossy().into_owned();
    if !is_regular_non_reparse_file(&node) {
        return NodeFirewallStatus {
            runtime_installed: false,
            node_path,
            private_allowed: false,
            public_allowed: false,
            has_block_rule: false,
            checked: false,
            summary: "Node.js runtime is not installed.".to_owned(),
        };
    }
    let system_root = environment_system_root();
    let system_drive = environment_system_drive();
    let evaluation = show_invariant_firewall_rules()
        .map(|output| {
            evaluate_invariant_rules_with_environment(&output, &node, &system_root, &system_drive)
        })
        .or_else(|powershell_error| {
            show_all_firewall_rules()
                .map(|output| {
                    evaluate_netsh_rules_with_environment(
                        &output,
                        &node,
                        &system_root,
                        &system_drive,
                    )
                })
                .map_err(|netsh_error| {
                    format!("Windows PowerShell: {powershell_error}; netsh fallback: {netsh_error}")
                })
        });
    match evaluation {
        Ok(evaluation) => NodeFirewallStatus {
            runtime_installed: true,
            node_path,
            private_allowed: evaluation.private_allowed,
            public_allowed: evaluation.public_allowed,
            has_block_rule: evaluation.has_block_rule,
            checked: true,
            summary: allowed_summary(&evaluation),
        },
        Err(detail) => {
            let detail = sanitize_single_line(&detail);
            NodeFirewallStatus {
                runtime_installed: true,
                node_path,
                private_allowed: false,
                public_allowed: false,
                has_block_rule: false,
                checked: false,
                summary: if detail.is_empty() {
                    "Windows Firewall status unavailable.".to_owned()
                } else {
                    format!("Windows Firewall status unavailable ({detail}).")
                },
            }
        }
    }
}

fn validate_firewall_program_text(value: &str) -> Result<(), FirewallError> {
    if value.is_empty() {
        return Err(FirewallError::UnsafeNodePath(
            "the path is empty".to_owned(),
        ));
    }
    for character in value.chars() {
        if character == '"' || character == '\'' {
            return Err(FirewallError::UnsafeNodePath(
                "quotes are not allowed".to_owned(),
            ));
        }
        if character.is_ascii_control() || character == '\u{7f}' {
            return Err(FirewallError::UnsafeNodePath(
                "control characters are not allowed".to_owned(),
            ));
        }
        if matches!(character, '%' | '!') {
            return Err(FirewallError::UnsafeNodePath(
                "cmd expansion characters are not allowed".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Validate that the firewall target is the launcher's own regular,
/// non-reparse `node.exe` below normal managed directories. Only the validated
/// text is later embedded in the fixed elevated cmd.exe parameter string.
fn validate_node_firewall_target(root: &Path) -> Result<PathBuf, FirewallError> {
    crate::paths::validate_root_path(root).map_err(|error| match error {
        crate::paths::RootPathError::Unavailable { .. } => FirewallError::NodeNotInstalled,
        other => FirewallError::UnsafeNodePath(other.to_string()),
    })?;
    let layout = LauncherLayout::new(root);
    for (directory, label) in [
        (layout.launcher_dir(), "Launcher"),
        (layout.runtime_dir(), "Launcher\\runtime"),
        (layout.node_dir(), "Launcher\\runtime\\node"),
    ] {
        let metadata =
            fs::symlink_metadata(&directory).map_err(|_| FirewallError::NodeNotInstalled)?;
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&directory, &metadata)
        {
            return Err(FirewallError::UnsafeNodePath(format!(
                "{label} is not a normal directory"
            )));
        }
    }
    let node = layout.node_exe();
    let metadata = fs::symlink_metadata(&node).map_err(|_| FirewallError::NodeNotInstalled)?;
    if !metadata.file_type().is_file() {
        return Err(FirewallError::UnsafeNodePath(
            "node.exe is not a regular file".to_owned(),
        ));
    }
    if crate::file_ops::is_forbidden_link_reparse(&node, &metadata) {
        return Err(FirewallError::UnsafeNodePath(
            "node.exe is a reparse point".to_owned(),
        ));
    }
    let text = node
        .to_str()
        .ok_or_else(|| FirewallError::UnsafeNodePath("the path is not valid Unicode".to_owned()))?;
    validate_firewall_program_text(text).map_err(|error| match error {
        FirewallError::UnsafeNodePath(reason) => {
            FirewallError::UnsafeNodePath(format!("{reason}; {}", node.display()))
        }
        other => other,
    })?;
    Ok(node)
}

fn build_firewall_command_parameters(
    netsh_exe: &Path,
    node_exe: &Path,
) -> Result<String, FirewallError> {
    let netsh = netsh_exe.to_str().ok_or_else(|| {
        FirewallError::ElevationStart("the netsh path is not valid Unicode".to_owned())
    })?;
    let node = node_exe.to_str().ok_or_else(|| {
        FirewallError::UnsafeNodePath("the Node.js path is not valid Unicode".to_owned())
    })?;
    validate_firewall_program_text(netsh).map_err(|error| {
        FirewallError::ElevationStart(format!("unsafe system tool path: {error}"))
    })?;
    validate_firewall_program_text(node)?;
    let inner = format!(
        "\"{netsh}\" advfirewall firewall delete rule name=all program=\"{node}\" dir=in & \"{netsh}\" advfirewall firewall add rule name=\"{NODE_FIREWALL_RULE_NAME}\" dir=in action=allow program=\"{node}\" profile=private,public enable=yes"
    );
    Ok(format!("/D /S /C \"{inner}\""))
}

#[cfg(windows)]
fn run_elevated_firewall_fix(root: &Path) -> Result<(), FirewallError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let node = validate_node_firewall_target(root)?;
    let system32 = system32_directory();
    let netsh = system32.join("netsh.exe");
    let cmd = system32.join("cmd.exe");
    if !netsh.is_file() {
        return Err(FirewallError::ElevationStart(format!(
            "{} was not found",
            netsh.display()
        )));
    }
    if !cmd.is_file() {
        return Err(FirewallError::ElevationStart(format!(
            "{} was not found",
            cmd.display()
        )));
    }
    let parameters = build_firewall_command_parameters(&netsh, &node)?;

    let verb = wide(OsStr::new("runas"));
    let file = wide(cmd.as_os_str());
    let params = wide(OsStr::new(&parameters));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_HIDE;
    let launched = unsafe { ShellExecuteExW(&mut info) };
    if launched == 0 {
        let error_code = unsafe { GetLastError() };
        if error_code == ERROR_CANCELLED {
            return Err(FirewallError::ElevationCancelled);
        }
        let detail = std::io::Error::from_raw_os_error(error_code as i32).to_string();
        return Err(FirewallError::ElevationStart(detail));
    }
    if info.hProcess.is_null() {
        return Err(FirewallError::ElevationStart(
            "Windows did not return the firewall command process.".to_owned(),
        ));
    }
    let wait = unsafe { WaitForSingleObject(info.hProcess, ELEVATED_COMMAND_TIMEOUT_MS) };
    let result = if wait == WAIT_OBJECT_0 {
        let mut exit_code = 1_u32;
        let queried = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
        if queried == 0 {
            Err(FirewallError::ElevationStart(
                std::io::Error::last_os_error().to_string(),
            ))
        } else if exit_code == 0 {
            Ok(())
        } else {
            Err(FirewallError::RuleCommandFailed(exit_code))
        }
    } else if wait == WAIT_TIMEOUT {
        unsafe {
            TerminateProcess(info.hProcess, 1);
        }
        Err(FirewallError::ElevationStart(
            "the firewall command did not finish in time".to_owned(),
        ))
    } else {
        Err(FirewallError::ElevationStart(
            std::io::Error::last_os_error().to_string(),
        ))
    };
    unsafe {
        CloseHandle(info.hProcess);
    }
    result
}

#[cfg(not(windows))]
fn run_elevated_firewall_fix(_root: &Path) -> Result<(), FirewallError> {
    Err(FirewallError::ElevationStart(
        "Windows Firewall is only available on Windows".to_owned(),
    ))
}

fn allow_node_in_firewall_for_root(root: &Path) -> Result<NodeFirewallStatus, FirewallError> {
    run_elevated_firewall_fix(root)?;
    Ok(check_node_firewall_status_for_root(root))
}

/// Read-only firewall check used by Diagnostics, the Settings firewall card,
/// and the plain-text support report. Safe to run without elevation.
#[tauri::command]
pub async fn check_node_firewall_status(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<NodeFirewallStatus, SessionCommandError> {
    let root = paths.root();
    tokio::task::spawn_blocking(move || check_node_firewall_status_for_root(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "firewall_check_failed",
                format!("The Windows Firewall check stopped unexpectedly: {error}"),
                true,
            )
        })
}

/// Ask Windows for administrator permission, remove inbound rules for this
/// exact Node.js path, add the OpenWF allow rule for Private and Public, and
/// return the freshly checked status.
#[tauri::command]
pub async fn allow_node_in_firewall(
    paths: State<'_, Arc<AppPaths>>,
) -> Result<NodeFirewallStatus, SessionCommandError> {
    ensure_configured(paths.as_ref(), "allowing Node.js through Windows Firewall")?;
    let root = paths.root();
    tokio::task::spawn_blocking(move || allow_node_in_firewall_for_root(&root))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "firewall_worker_failed",
                format!("Waiting for the Windows Firewall update stopped unexpectedly: {error}"),
                true,
            )
        })?
        .map_err(firewall_error_to_command)
}

#[cfg(test)]
mod tests {
    use super::{
        FirewallError, build_firewall_command_parameters, check_node_firewall_status_for_root,
        evaluate_invariant_rules_with_environment, evaluate_netsh_rules_with_environment,
        validate_firewall_program_text, validate_node_firewall_target,
    };
    use crate::layout::LauncherLayout;
    use std::path::Path;
    use tempfile::tempdir;

    const NODE_PATH: &str = r"C:\Games\OpenWF\Launcher\runtime\node\node.exe";

    fn rule_block(
        name: &str,
        enabled: &str,
        direction: &str,
        profiles: &str,
        program: &str,
        action: &str,
    ) -> String {
        format!(
            "Rule Name:                            {name}\n----------------------------------------------------------------------\nEnabled:                              {enabled}\nDirection:                            {direction}\nProfiles:                             {profiles}\nGrouping:                             test\nProgram:                              {program}\nInterfaceType:                        Any\nAction:                               {action}\n\n"
        )
    }

    fn evaluate(output: &str, node_path: &str) -> super::FirewallRuleEvaluation {
        evaluate_netsh_rules_with_environment(output, Path::new(node_path), r"C:\Windows", "C:")
    }

    fn evaluate_invariant(output: &str, node_path: &str) -> super::FirewallRuleEvaluation {
        evaluate_invariant_rules_with_environment(output, Path::new(node_path), r"C:\Windows", "C:")
    }

    #[test]
    fn netsh_parser_accepts_private_and_public_allow_rules_for_the_exact_node_path() {
        let output = rule_block(
            "Node.js JavaScript Runtime",
            "Yes",
            "In",
            "Private,Public",
            NODE_PATH,
            "Allow",
        );
        let evaluation = evaluate(&output, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);

        let any_profile = rule_block("Node any", "Yes", "In", "Any", NODE_PATH, "Allow");
        let evaluation = evaluate(&any_profile, NODE_PATH);
        assert!(evaluation.private_allowed && evaluation.public_allowed);
    }

    #[test]
    fn netsh_parser_private_only_rule_reports_public_missing() {
        let output = rule_block(
            "Node private only",
            "Yes",
            "In",
            "Private",
            NODE_PATH,
            "Allow",
        );
        let evaluation = evaluate(&output, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);

        let output = rule_block(
            "Node domain and private",
            "Yes",
            "In",
            "Domain, Private",
            NODE_PATH,
            "Allow",
        );
        let evaluation = evaluate(&output, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
    }

    #[test]
    fn netsh_parser_explicit_block_rule_overrides_allow_rules() {
        let output = format!(
            "{}{}",
            rule_block(
                "Node allow",
                "Yes",
                "In",
                "Private,Public",
                NODE_PATH,
                "Allow"
            ),
            rule_block(
                "Node block",
                "Yes",
                "In",
                "Private,Public",
                NODE_PATH,
                "Block"
            )
        );
        let evaluation = evaluate(&output, NODE_PATH);
        assert!(!evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(evaluation.has_block_rule);

        let public_only_block = format!(
            "{}{}",
            rule_block(
                "Node allow",
                "Yes",
                "In",
                "Private,Public",
                NODE_PATH,
                "Allow"
            ),
            rule_block(
                "Node block public",
                "Yes",
                "In",
                "Public",
                NODE_PATH,
                "Block"
            )
        );
        let evaluation = evaluate(&public_only_block, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(evaluation.has_block_rule);
    }

    #[test]
    fn netsh_parser_ignores_disabled_outbound_domain_and_unrelated_node_paths() {
        let output = format!(
            "{}{}{}{}{}{}",
            rule_block(
                "Other node allow",
                "Yes",
                "In",
                "Private,Public",
                r"C:\Other\node\node.exe",
                "Allow"
            ),
            rule_block(
                "Suffixed node allow",
                "Yes",
                "In",
                "Private,Public",
                r"C:\Games\OpenWF\Launcher\runtime\node\node.exe.bak",
                "Allow"
            ),
            rule_block(
                "Disabled allow",
                "No",
                "In",
                "Private,Public",
                NODE_PATH,
                "Allow"
            ),
            rule_block(
                "Outbound allow",
                "Yes",
                "Out",
                "Private,Public",
                NODE_PATH,
                "Allow"
            ),
            rule_block("Domain only", "Yes", "In", "Domain", NODE_PATH, "Allow"),
            rule_block(
                "Disabled block",
                "No",
                "In",
                "Private,Public",
                NODE_PATH,
                "Block"
            )
        );
        let evaluation = evaluate(&output, NODE_PATH);
        assert!(!evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);
    }

    #[test]
    fn netsh_parser_normalizes_case_slashes_and_system_environment_paths() {
        let output = rule_block(
            "Case and slashes",
            "Yes",
            "In",
            "Private,Public",
            r"c:/games//openwf/launcher/runtime/node/node.exe",
            "Allow",
        );
        let evaluation = evaluate(&output, r"c:\GAMES\OpenWF\Launcher\runtime\node\node.exe");
        assert!(evaluation.private_allowed && evaluation.public_allowed);

        let expanded = rule_block(
            "Expanded system root",
            "Yes",
            "In",
            "Private,Public",
            r"%SystemRoot%\System32\custom\node.exe",
            "Allow",
        );
        let evaluation = evaluate(&expanded, r"C:\Windows\System32\custom\node.exe");
        assert!(evaluation.private_allowed && evaluation.public_allowed);

        let normalized =
            super::normalize_program_path(r"%systemroot%/System32//node.exe", r"C:\Windows", "C:");
        assert_eq!(normalized, r"c:\windows\system32\node.exe");
        let unc_prefix =
            super::normalize_program_path(r"\\?\C:\Games\OpenWF\node.exe", r"C:\Windows", "C:");
        assert_eq!(unc_prefix, r"c:\games\openwf\node.exe");
    }

    #[test]
    fn invariant_parser_accepts_private_and_public_allow_rules_for_exact_node_path() {
        let output = format!("Private, Public\tAllow\t{NODE_PATH}\r\n");
        let evaluation = evaluate_invariant(&output, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);

        let any_profile = format!("Any\tAllow\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&any_profile, NODE_PATH);
        assert!(evaluation.private_allowed && evaluation.public_allowed);

        let normalized = format!(
            "Private,Public\tAllow\t{}\n",
            r"c:/games//openwf/launcher/runtime/node/node.exe"
        );
        let evaluation = evaluate_invariant(&normalized, NODE_PATH);
        assert!(evaluation.private_allowed && evaluation.public_allowed);
    }

    #[test]
    fn invariant_parser_private_only_rule_reports_public_missing() {
        let output = format!("Private\tAllow\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&output, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);

        let domain_and_private = format!("Domain, Private\tAllow\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&domain_and_private, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);
    }

    #[test]
    fn invariant_parser_explicit_block_rule_overrides_allow_rules() {
        let both =
            format!("Private, Public\tAllow\t{NODE_PATH}\nPrivate, Public\tBlock\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&both, NODE_PATH);
        assert!(!evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(evaluation.has_block_rule);

        let public_only_block =
            format!("Private, Public\tAllow\t{NODE_PATH}\nPublic\tBlock\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&public_only_block, NODE_PATH);
        assert!(evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(evaluation.has_block_rule);

        let private_only_block =
            format!("Private, Public\tAllow\t{NODE_PATH}\nPrivate\tBlock\t{NODE_PATH}\n");
        let evaluation = evaluate_invariant(&private_only_block, NODE_PATH);
        assert!(!evaluation.private_allowed);
        assert!(evaluation.public_allowed);
        assert!(evaluation.has_block_rule);
    }

    #[test]
    fn invariant_parser_ignores_unrelated_program_paths_and_malformed_rows() {
        let output = format!(
            "Private, Public\tAllow\t{}\nPrivate, Public\tAllow\t{}\nPrivate, Public\tAllow\tSystem\nPrivate, Public\tAllow\n\n",
            r"C:\Other\node\node.exe", r"C:\Games\OpenWF\Launcher\runtime\node\node.exe.bak"
        );
        let evaluation = evaluate_invariant(&output, NODE_PATH);
        assert!(!evaluation.private_allowed);
        assert!(!evaluation.public_allowed);
        assert!(!evaluation.has_block_rule);
    }

    #[test]
    fn firewall_check_reports_missing_runtime_without_running_netsh() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        let status = check_node_firewall_status_for_root(&root);
        assert!(!status.runtime_installed);
        assert!(!status.checked);
        assert!(!status.private_allowed);
        assert!(!status.public_allowed);
        assert!(!status.has_block_rule);
        assert!(status.node_path.ends_with(r"node.exe"));
        assert!(
            status.summary.contains("not installed"),
            "{}",
            status.summary
        );
    }

    #[test]
    fn firewall_program_path_text_rejects_quotes_controls_del_and_cmd_expansion() {
        for bad in [
            "",
            "C:\\Games\\bad\"name\\node.exe",
            "C:\\Games\\bad'name\\node.exe",
            "C:\\Games\\bad\u{1}name\\node.exe",
            "C:\\Games\\bad\tname\\node.exe",
            "C:\\Games\\bad\nname\\node.exe",
            "C:\\Games\\bad\rname\\node.exe",
            "C:\\Games\\bad\u{7f}name\\node.exe",
            "C:\\Games\\bad%TEMP%\\node.exe",
            "C:\\Games\\bad!name\\node.exe",
        ] {
            assert!(
                validate_firewall_program_text(bad).is_err(),
                "accepted unsafe firewall path {bad:?}"
            );
        }
        validate_firewall_program_text(r"C:\Program Files (x86)\OpenWF Games\node.exe")
            .expect("spaces and parentheses are safe inside the quoted path");
    }

    #[test]
    fn firewall_command_parameters_have_the_fixed_delete_then_add_sequence() {
        let parameters = build_firewall_command_parameters(
            Path::new(r"C:\Windows\System32\netsh.exe"),
            Path::new(r"C:\Games\OpenWF\node.exe"),
        )
        .expect("build command");
        assert!(parameters.starts_with(r#"/D /S /C ""C:\Windows\System32\netsh.exe""#));
        assert!(parameters.contains(
            r#"advfirewall firewall delete rule name=all program="C:\Games\OpenWF\node.exe" dir=in"#
        ));
        assert!(parameters.contains(
            r#"advfirewall firewall add rule name="OpenWF-Launcher Node.js" dir=in action=allow program="C:\Games\OpenWF\node.exe" profile=private,public enable=yes"#
        ));
        let delete_at = parameters.find("delete rule").unwrap();
        let add_at = parameters.find("add rule").unwrap();
        assert!(delete_at < add_at);
        assert!(parameters.contains(" & "));

        assert!(
            build_firewall_command_parameters(
                Path::new(r"C:\Windows\System32\netsh.exe"),
                Path::new(r"C:\Games\bad%TEMP%\node.exe"),
            )
            .is_err(),
            "unsafe node paths must be rejected before constructing cmd parameters"
        );
    }

    #[test]
    fn firewall_query_suppresses_empty_rule_collection_errors() {
        assert!(
            super::FIREWALL_QUERY_SCRIPT
                .contains("Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue")
        );
        assert!(super::FIREWALL_QUERY_SCRIPT.contains(
            "Get-NetFirewallRule -Direction Inbound -Enabled True -ErrorAction SilentlyContinue"
        ));
    }

    #[test]
    fn firewall_target_validation_accepts_only_regular_managed_node_exe() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        let layout = LauncherLayout::new(&root);
        std::fs::create_dir_all(layout.node_dir()).unwrap();
        let node = layout.node_exe();
        std::fs::write(&node, b"placeholder").unwrap();
        assert_eq!(validate_node_firewall_target(&root).unwrap(), node);

        // A directory named node.exe is not a regular file.
        std::fs::remove_file(&node).unwrap();
        std::fs::create_dir(&node).unwrap();
        assert!(matches!(
            validate_node_firewall_target(&root),
            Err(FirewallError::UnsafeNodePath(_))
        ));
        std::fs::remove_dir(&node).unwrap();
        assert!(matches!(
            validate_node_firewall_target(&root),
            Err(FirewallError::NodeNotInstalled)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn firewall_target_validation_rejects_junctioned_runtime_and_node_directories() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("launcher");
        let layout = LauncherLayout::new(&root);
        std::fs::create_dir_all(layout.runtime_dir()).unwrap();
        let outside = temp.path().join("outside-node");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("node.exe"), b"placeholder").unwrap();
        let link = layout.node_dir();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
        let error = validate_node_firewall_target(&root).expect_err("junction must be refused");
        assert!(matches!(error, FirewallError::UnsafeNodePath(_)), "{error}");
        std::fs::remove_dir(&link).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn firewall_target_validation_rejects_junctioned_ancestor_above_root() {
        let temp = tempdir().unwrap();
        let outside_parent = temp.path().join("outside-parent");
        let real_root = outside_parent.join("launcher");
        let layout = LauncherLayout::new(&real_root);
        std::fs::create_dir_all(layout.node_dir()).unwrap();
        std::fs::write(layout.node_exe(), b"placeholder").unwrap();
        let link = temp.path().join("linked-parent");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside_parent)
            .status()
            .unwrap();
        assert!(status.success(), "create ancestor junction fixture");
        let rooted_through_junction = link.join("launcher");
        assert!(
            LauncherLayout::new(&rooted_through_junction)
                .node_exe()
                .is_file()
        );
        let error = validate_node_firewall_target(&rooted_through_junction)
            .expect_err("ancestor junction must be refused");
        assert!(matches!(error, FirewallError::UnsafeNodePath(_)), "{error}");
        std::fs::remove_dir(&link).unwrap();
    }
}
