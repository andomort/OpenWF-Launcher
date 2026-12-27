//! Plain-text, redacted support diagnostics and bounded recent log tails.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{Local, Utc};
use serde_json::Value;
use tauri::State;

use crate::bootstrapper_updates::{
    load_state as load_bootstrapper_state, verified_cached_dll, verified_cached_hotfix,
};
use crate::installed_manifest::load_manifest;
use crate::layout::LauncherLayout;
use crate::preferences::load_preferences;
use crate::runtime_manifest::verify_runtime;
use crate::server_data::read_configured_ports;
use crate::server_ports::{LauncherOwnedPorts, PortState, check_ports};
use crate::server_updates::{installed_commit, read_server_check, read_server_state};
use crate::session_service::{AppPaths, SessionCommandError, SessionManager};

const REPORT_LOG_LINES_PER_FILE: usize = 60;
const REPORT_LOG_LINES_TOTAL: usize = 400;
const PRIORITY_LOG_NAMES: [&str; 6] = [
    "launcher.log",
    "sns-service.stderr.log",
    "updater.log",
    "bootstrap.log",
    "mango-base.log",
    "sns-service.stdout.log",
];
const MAX_LOG_READ_BYTES: u64 = 2 * 1024 * 1024 + 64 * 1024;

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "email",
        "secret",
        "token",
        "key",
        "credential",
        "cookie",
        "session",
        "authorization",
        "auth",
        "private",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// Remove sensitive object fields entirely and recursively redact nested data.
fn redact_json(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut redacted = serde_json::Map::new();
            for (key, item) in object {
                if sensitive_key(key) {
                    continue;
                }
                redacted.insert(key.clone(), redact_json(item));
            }
            Value::Object(redacted)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        other => other.clone(),
    }
}

fn config_summary(path: &Path) -> String {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return "Not present.".to_owned();
        }
        Err(error) => return format!("Could not inspect file: {error}"),
    };
    if crate::file_ops::is_forbidden_link_reparse(path, &metadata)
        || !metadata.file_type().is_file()
    {
        return "Skipped: not a normal file.".to_owned();
    }
    if metadata.len() > 512 * 1024 {
        return format!("Skipped: unexpectedly large ({} bytes).", metadata.len());
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return format!("Could not read file: {error}"),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value @ Value::Object(_)) => value,
        Ok(_) => return "Invalid: top-level JSON value is not an object.".to_owned(),
        Err(error) => return format!("Invalid JSON: {error}"),
    };
    let redacted = redact_json(&value);
    serde_json::to_string_pretty(&redacted)
        .unwrap_or_else(|_| "Could not serialize redacted config summary.".to_owned())
}

fn contains_email_address(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut search_from = 0;
    while let Some(offset) = bytes[search_from..].iter().position(|byte| *byte == b'@') {
        let at = search_from + offset;
        search_from = at + 1;
        if at == 0 {
            continue;
        }
        let mut local_cursor = at;
        while local_cursor > 0 {
            let byte = bytes[local_cursor - 1];
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-') {
                local_cursor -= 1;
            } else {
                break;
            }
        }
        if local_cursor == at {
            continue;
        }

        let domain_start = at + 1;
        if domain_start >= bytes.len() || !bytes[domain_start].is_ascii_alphanumeric() {
            continue;
        }
        let mut labels = Vec::new();
        let mut label_start = domain_start;
        let mut cursor = domain_start;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if byte.is_ascii_alphanumeric() || byte == b'-' {
                cursor += 1;
            } else if byte == b'.' {
                if cursor == label_start {
                    break;
                }
                labels.push((label_start, cursor));
                label_start = cursor + 1;
                cursor += 1;
            } else {
                break;
            }
        }
        if label_start < cursor {
            labels.push((label_start, cursor));
        }
        if labels.len() < 2 {
            continue;
        }
        let valid_labels = labels.iter().all(|&(start, end)| {
            let label = &bytes[start..end];
            !label.is_empty()
                && label[0].is_ascii_alphanumeric()
                && label[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        });
        let tld = labels.last().map(|(start, end)| &bytes[*start..*end]);
        if valid_labels
            && tld.is_some_and(|label| {
                !label.is_empty() && label.iter().all(u8::is_ascii_alphanumeric)
            })
        {
            return true;
        }
    }
    false
}

fn sensitive_log_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let has_sensitive_marker = [
        "password",
        "passwd",
        "secret",
        "token",
        "api_key",
        "apikey",
        "authorization",
        "cookie",
        "autologin_email",
        "autologin_password",
        "email",
        "bearer ",
        "key=",
    ]
    .iter()
    .any(|word| lower.contains(word));
    has_sensitive_marker || contains_email_address(line)
}

fn is_plain_safe_log_line(line: &str) -> bool {
    !sensitive_log_line(line)
}

fn sanitize_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character == '\n' || character == '\t' || !character.is_control() {
                character
            } else {
                ' '
            }
        })
        .collect()
}

fn collect_log_files(directory: &Path, output: &mut Vec<PathBuf>) {
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return;
    };
    if !metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(directory, &metadata)
    {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_log_files(&path, output);
        } else if kind.is_file() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".log") || name.contains(".log.") {
                output.push(path);
            }
        }
    }
}

fn tail_lines(path: &Path, maximum: usize) -> Vec<String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(path, &metadata) =>
        {
            metadata
        }
        _ => return Vec::new(),
    };
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Vec::new(),
    };
    let length = metadata.len();
    if length > MAX_LOG_READ_BYTES {
        let _ = file.seek(SeekFrom::Start(length - MAX_LOG_READ_BYTES));
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let truncated = length > MAX_LOG_READ_BYTES;
    let text = String::from_utf8_lossy(&bytes);
    let mut raw_lines = text.lines();
    if truncated {
        // Seeking into the middle of a large file starts on a partial line.
        raw_lines.next();
    }
    let mut lines: Vec<String> = raw_lines
        .map(|line| {
            let clean = sanitize_text(line.trim_end_matches('\r'));
            if is_plain_safe_log_line(&clean) {
                clean
            } else {
                "[REDACTED sensitive log line]".to_owned()
            }
        })
        .collect();
    if lines.len() > maximum {
        lines = lines.split_off(lines.len() - maximum);
    }
    lines
}

fn log_file_priority(path: &Path) -> usize {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if let Some(index) = PRIORITY_LOG_NAMES
        .iter()
        .position(|candidate| *candidate == name)
    {
        return index;
    }
    let base_name = name
        .rsplit_once('.')
        .and_then(|(base, generation)| generation.parse::<usize>().ok().map(|_| base))
        .unwrap_or(name.as_str());
    PRIORITY_LOG_NAMES.len()
        + PRIORITY_LOG_NAMES
            .iter()
            .position(|candidate| *candidate == base_name)
            .unwrap_or(PRIORITY_LOG_NAMES.len())
}

fn log_section(root: &Path) -> String {
    let mut files = Vec::new();
    collect_log_files(&LauncherLayout::new(root).logs_dir(), &mut files);
    files.sort_by_key(|path| {
        let priority = log_file_priority(path);
        let modified = fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        (priority, std::cmp::Reverse(modified))
    });
    let mut output = String::new();
    let mut remaining = REPORT_LOG_LINES_TOTAL;
    for path in files {
        if remaining == 0 {
            break;
        }
        let lines = tail_lines(&path, REPORT_LOG_LINES_PER_FILE.min(remaining));
        if lines.is_empty() {
            continue;
        }
        remaining = remaining.saturating_sub(lines.len());
        let relative = path.strip_prefix(root).unwrap_or(&path);
        output.push_str(&format!(
            "\n--- {} (last {} lines) ---\n",
            relative.display(),
            lines.len()
        ));
        for line in lines {
            output.push_str(&line);
            output.push('\n');
        }
    }
    if output.is_empty() {
        "No acquisition or runtime logs found.".to_owned()
    } else {
        output.push_str(&format!(
            "\n[Log tail limit: up to {REPORT_LOG_LINES_PER_FILE} lines per file, {REPORT_LOG_LINES_TOTAL} lines total.]\n"
        ));
        output
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024_u64.pow(3) {
        format!("{:.2} GiB", bytes as f64 / 1024_f64.powi(3))
    } else {
        format!("{:.1} MiB", bytes as f64 / 1024_f64.powi(2))
    }
}

fn disk_free(root: &Path) -> String {
    match crate::disk_space::info(root) {
        Ok(space) => format!(
            "{} available of {} total",
            format_bytes(space.available_bytes),
            format_bytes(space.total_bytes)
        ),
        Err(_) => "Unavailable (folder does not exist or cannot be queried).".to_owned(),
    }
}

#[cfg(windows)]
pub(crate) fn os_version() -> String {
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        service_pack: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
    }
    let mut info = OsVersionInfoW {
        size: std::mem::size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        service_pack: [0; 128],
    };
    let status = unsafe { RtlGetVersion(&mut info) };
    if status == 0 && info.major > 0 {
        format!(
            "Windows {}.{} (build {})",
            info.major, info.minor, info.build
        )
    } else {
        format!("{} (version unavailable)", std::env::consts::OS)
    }
}

#[cfg(not(windows))]
pub(crate) fn os_version() -> String {
    std::env::consts::OS.to_owned()
}

fn port_state(state: PortState) -> &'static str {
    match state {
        PortState::Free => "free",
        PortState::Occupied => "occupied by another process",
        PortState::UsedByLauncher => "used by the active launcher session",
    }
}

fn runtime_and_updates_section(root: &Path) -> String {
    let mut output = String::new();
    let base = crate::vc_redist::check_vc_redist_status();
    let prerequisite_status = crate::vc_redist::check_windows_prerequisites_at(root);
    for line in crate::vc_redist::support_status_lines(&base, &prerequisite_status) {
        output.push_str(&line);
        output.push('\n');
    }
    let firewall = crate::firewall::check_node_firewall_status_for_root(root);
    output.push_str(&format!(
        "Node.js firewall: {}\n",
        firewall.summary.replace(['\r', '\n'], " ")
    ));
    match verify_runtime(root) {
        Ok(manifest) => {
            output.push_str("Runtime integrity: verified\n");
            for component in manifest.components {
                output.push_str(&format!(
                    "  {} = {} ({})\n",
                    component.name, component.version, component.path
                ));
            }
        }
        Err(error) => output.push_str(&format!("Runtime integrity: NOT verified: {error}\n")),
    }
    output.push_str(&format!(
        "Installed SpaceNinjaServer commit: {}\n",
        installed_commit(root).unwrap_or_else(|| "unknown".to_owned())
    ));
    if let Some(state) = read_server_state(root) {
        output.push_str(&format!(
            "SpaceNinjaServer state: commit {}, previous {}, archive SHA-256 {}, installed {}\n",
            state.commit,
            state.previous_commit.as_deref().unwrap_or("none"),
            state.archive_sha256,
            state.installed_at
        ));
    }
    match read_server_check(root) {
        Some(check) => output.push_str(&format!(
            "SpaceNinjaServer last check: {} at {}: {} (latest {})\n",
            check.status,
            check.checked_at,
            check.message,
            check.latest_commit.as_deref().unwrap_or("unknown")
        )),
        None => output.push_str("SpaceNinjaServer last check: none recorded\n"),
    }
    match load_bootstrapper_state(root) {
        Ok(state) => {
            output.push_str(&format!(
                "Bootstrapper active state: version {}, DLL SHA-256 {}, hotfix {}, hotfix SHA-256 {}\n",
                state.version,
                state.sha256,
                if state.hotfix.is_empty() { "(none)" } else { &state.hotfix },
                if state.hotfix_sha256.is_empty() { "(none)" } else { &state.hotfix_sha256 }
            ));
            output.push_str(&format!(
                "Bootstrapper cache verification: DLL {}, hotfix {}\n",
                if verified_cached_dll(root, &state).is_ok() {
                    "verified"
                } else {
                    "missing or invalid"
                },
                if state.hotfix.is_empty() {
                    if crate::bootstrapper_updates::cached_hotfix_path(root).exists() {
                        "stale file present"
                    } else {
                        "none active"
                    }
                } else if verified_cached_hotfix(root, &state)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    "verified"
                } else {
                    "missing or invalid"
                }
            ));
            if let Some(check) = state.last_check {
                output.push_str(&format!(
                    "Bootstrapper last check: {} at {}: {}\n",
                    check.status, check.at, check.message
                ));
            }
        }
        Err(error) => output.push_str(&format!("Bootstrapper update state unreadable: {error}\n")),
    }
    match load_preferences(root) {
        Ok(preferences) => output.push_str(&format!(
            "Launch auto-updates: SpaceNinjaServer {}, Bootstrapper + Hotfix.owf {}\n",
            if preferences.auto_update_server {
                "enabled"
            } else {
                "disabled"
            },
            if preferences.auto_update_bootstrapper {
                "enabled"
            } else {
                "disabled"
            }
        )),
        Err(error) => output.push_str(&format!(
            "Launcher preferences unreadable: {}\n",
            error.message
        )),
    }
    output
}

fn installed_builds_section(root: &Path) -> String {
    let games = LauncherLayout::new(root).games_dir();
    let Ok(entries) = fs::read_dir(&games) else {
        return "No installed builds found.\n".to_owned();
    };
    let mut builds = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&path, &metadata)
        {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        match load_manifest(&path) {
            Ok(manifest) => builds.push(format!(
                "  {id}: version {}, catalog {}, Bootstrapper {}, Sideloadify {}, {} recorded files\n",
                manifest.target_version,
                if manifest.catalog_id.is_empty() { "(legacy)" } else { &manifest.catalog_id },
                manifest.bootstrapper_dll.as_deref().unwrap_or("none (legacy launch)"),
                if manifest.sideload_required { "required" } else { "not required" },
                manifest.files.len()
            )),
            Err(error) => builds.push(format!("  {id}: manifest unreadable: {error}\n")),
        }
    }
    builds.sort();
    if builds.is_empty() {
        "No installed builds found.\n".to_owned()
    } else {
        let mut output = format!("Installed builds: {}\n", builds.len());
        for build in builds {
            output.push_str(&build);
        }
        output
    }
}

fn client_configs_section(root: &Path) -> String {
    let games = LauncherLayout::new(root).games_dir();
    let Ok(entries) = fs::read_dir(&games) else {
        return "No installed Client Config.json files found.\n".to_owned();
    };
    let mut configs = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let instance = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&instance) else {
            continue;
        };
        if !metadata.file_type().is_dir()
            || crate::file_ops::is_forbidden_link_reparse(&instance, &metadata)
        {
            continue;
        }
        let path = instance.join("OpenWF").join("Client Config.json");
        if path.exists() {
            configs.push((entry.file_name().to_string_lossy().into_owned(), path));
        }
    }
    configs.sort_by(|left, right| left.0.cmp(&right.0));
    if configs.is_empty() {
        return "No installed Client Config.json files found.\n".to_owned();
    }
    let mut output = String::new();
    for (id, path) in configs {
        output.push_str(&format!("\n[{id}] OpenWF/Client Config.json (redacted)\n"));
        output.push_str(&config_summary(&path));
        output.push('\n');
    }
    output
}

fn optional_services_section(root: &Path) -> String {
    let mut output = String::new();
    match crate::optional_services::stripped_assets_status_for_root(root) {
        Ok(status) => output.push_str(&format!(
            "Stripped assets: {}\n",
            if status.installed {
                "installed"
            } else {
                "not installed"
            }
        )),
        Err(error) => output.push_str(&format!(
            "Stripped assets: unavailable ({})\n",
            error.message.replace(['\r', '\n'], " ")
        )),
    }
    match crate::optional_services::optional_services_status_for_root(root) {
        Ok(status) => {
            for service in [&status.chat, &status.hub] {
                output.push_str(&format!(
                    "{}: {}\n",
                    service.label,
                    if service.installed {
                        "installed"
                    } else {
                        "not installed"
                    }
                ));
            }
        }
        Err(error) => {
            let message = error.message.replace(['\r', '\n'], " ");
            output.push_str(&format!("Chat server: unavailable ({message})\n"));
            output.push_str(&format!("Hub server: unavailable ({message})\n"));
        }
    }
    output
}

fn mods_summary_section(root: &Path) -> String {
    crate::mod_manager::support_mods_summary(root)
}

pub(crate) fn build_support_report(root: &Path, owned: Option<LauncherOwnedPorts>) -> String {
    build_support_report_for_environment(root, owned, &crate::paths::RootEnvironment::current())
}

fn build_support_report_for_environment(
    root: &Path,
    owned: Option<LauncherOwnedPorts>,
    environment: &crate::paths::RootEnvironment,
) -> String {
    let resolution = crate::paths::resolve_root_read_only_with(environment);
    let mut report = String::new();
    report.push_str("OpenWF-Launcher support report\n");
    report.push_str("==============================\n");
    report.push_str(&format!("Generated (UTC): {}\n", Utc::now().to_rfc3339()));
    report.push_str(&format!(
        "Launcher version: {}\n",
        env!("CARGO_PKG_VERSION")
    ));
    report.push_str(&format!("Operating system: {}\n", os_version()));
    report.push_str(&format!("Active launcher root: {}\n", root.display()));
    report.push_str(&format!(
        "Root source: {:?} (first-run setup pending: {})\n",
        resolution.source, resolution.needs_setup
    ));
    report.push_str(&format!("Disk free space: {}\n", disk_free(root)));

    report.push_str("\n[Runtime and component updates]\n");
    report.push_str(&runtime_and_updates_section(root));

    report.push_str("\n[Installed builds]\n");
    report.push_str(&installed_builds_section(root));

    report.push_str("\n[Optional services]\n");
    report.push_str(&optional_services_section(root));

    report.push_str("\n[Mods summary]\n");
    report.push_str(&mods_summary_section(root));

    report.push_str("\n[Port check]\n");
    match read_configured_ports(root) {
        Ok((http, https)) => {
            let check = check_ports(http, https, owned);
            report.push_str(&format!(
                "HTTP {}: {}; HTTPS {}: {}; active launcher session: {}\n",
                check.http.port,
                port_state(check.http.state),
                check.https.port,
                port_state(check.https.state),
                if check.session_active { "yes" } else { "no" }
            ));
            if let Some(pair) = check.suggested {
                report.push_str(&format!(
                    "Verified-free fallback currently available: HTTP {}, HTTPS {}\n",
                    pair.http_port, pair.https_port
                ));
            }
        }
        Err(error) => report.push_str(&format!("Port configuration unavailable: {error}\n")),
    }

    report.push_str("\n[SpaceNinjaServer configuration (redacted)]\n");
    let server_config_file = LauncherLayout::new(root).server_config_file();
    report.push_str(&format!("Path: {}\n", server_config_file.display()));
    report.push_str(&config_summary(&server_config_file));
    report.push('\n');

    report.push_str("\n[Bootstrapper client configurations (redacted)]\n");
    report.push_str(&client_configs_section(root));

    report.push_str("\n[Recent bounded logs]\n");
    report.push_str(
        "Note: older log lines may show a previous folder path if the launcher root was moved.\n",
    );
    report.push_str(&log_section(root));
    report
}

#[tauri::command]
pub async fn get_support_report(
    paths: State<'_, Arc<AppPaths>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<String, SessionCommandError> {
    sessions.reap_exited_game().await;
    let owned = sessions.owned_ports().await;
    let root = paths.root();
    tokio::task::spawn_blocking(move || build_support_report(&root, owned))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "support_report_failed",
                format!("Building the support report stopped unexpectedly: {error}"),
                true,
            )
        })
}

#[tauri::command]
pub async fn export_support_report(
    window: tauri::Window,
    paths: State<'_, Arc<AppPaths>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<Option<String>, SessionCommandError> {
    sessions.reap_exited_game().await;
    let owned = sessions.owned_ports().await;
    let root = paths.root();
    let report_root = root.clone();
    let report = tokio::task::spawn_blocking(move || build_support_report(&report_root, owned))
        .await
        .map_err(|error| {
            SessionCommandError::new(
                "support_report_failed",
                format!("Building the support report stopped unexpectedly: {error}"),
                true,
            )
        })?;
    let default_name = format!(
        "openwf-launcher-support-{}.txt",
        Local::now().format("%Y-%m-%d")
    );
    let selected = rfd::AsyncFileDialog::new()
        .set_title("Save OpenWF support report")
        .add_filter("Text files", &["txt"])
        .set_file_name(&default_name)
        .set_parent(&window)
        .save_file()
        .await;
    let Some(handle) = selected else {
        return Ok(None);
    };
    let path = handle.path().to_path_buf();
    fs::write(&path, report.as_bytes()).map_err(|error| {
        SessionCommandError::new(
            "support_report_write_failed",
            format!("Could not save the plain-text support report: {error}"),
            true,
        )
    })?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::{build_support_report, config_summary, redact_json, sensitive_log_line};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn support_report_redacts_config_and_log_secrets_and_is_plain_utf8_text() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("OpenWF-Core/ServerData")).unwrap();
        fs::create_dir_all(root.join("Games/demo/OpenWF")).unwrap();
        fs::create_dir_all(root.join("Launcher/logs/acquisition")).unwrap();
        fs::write(
            root.join("OpenWF-Core/ServerData/config.json"),
            r#"{"httpPort":18080,"bindAddress":"127.0.0.1","databasePassword":"server-password-secret","nested":{"api_key":"nested-api-key-secret","safe":"visible"},"autologin_email":"server-email-secret@example.test"}"#,
        )
        .unwrap();
        fs::write(
            root.join("Games/demo/OpenWF/Client Config.json"),
            r#"{"server_host":"127.0.0.1","http_port":18080,"autologin_password":"whirlpool-hash-secret","autologin_email":"private-player@example.test","token":"bearer-secret","keep_me":"visible-client"}"#,
        )
        .unwrap();
        fs::write(
            root.join("Launcher/logs/acquisition/mango-base.log"),
            "normal acquisition line\napi_key=log-secret-value\nautologin_password=another-hash\npassword reset visible? no\r\n\0binary\x01control\n",
        )
        .unwrap();
        let report = build_support_report(root, None);
        for secret in [
            "server-password-secret",
            "nested-api-key-secret",
            "server-email-secret@example.test",
            "whirlpool-hash-secret",
            "private-player@example.test",
            "bearer-secret",
            "log-secret-value",
            "another-hash",
        ] {
            assert!(!report.contains(secret), "secret leaked: {secret}");
        }
        for field in [
            "autologin_password",
            "autologin_email",
            "api_key",
            "token",
            "databasePassword",
        ] {
            assert!(!report.contains(field), "sensitive field leaked: {field}");
        }
        assert!(report.contains("normal acquisition line"));
        assert!(report.contains("[REDACTED sensitive log line]"));
        assert!(report.contains("visible-client"));
        assert!(report.contains("\"safe\": \"visible\""));
        assert!(report.contains("Launcher version:"));
        assert!(report.contains("Operating system:"));
        assert!(report.contains("Disk free space:"));
        assert!(report.contains("[Port check]"));
        assert!(
            report.lines().any(|line| {
                line == "Visual C++ x64 runtime: installed"
                    || line.starts_with("Visual C++ x64 runtime: missing (")
            }),
            "support report must include the Visual C++ runtime status"
        );
        assert!(
            report.contains("Windows runtime prerequisite"),
            "support report must include installed-build Windows runtime scan results"
        );
        assert!(
            report
                .lines()
                .any(|line| line.starts_with("Node.js firewall: ")),
            "support report must include the read-only Node.js firewall summary"
        );
        assert!(report.contains(
            "Note: older log lines may show a previous folder path if the launcher root was moved."
        ));
        assert!(!report.contains('\0'));
        assert!(report.is_char_boundary(report.len()));
        assert!(!report.starts_with("PK"));
        assert!(std::str::from_utf8(report.as_bytes()).is_ok());
    }

    #[test]
    fn redaction_recurses_through_arrays_and_non_objects_are_reported_without_raw_content() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"items":[{"secret":"hide","label":"keep"}],"access_token":"hide2"}"#,
        )
        .unwrap();
        let redacted = redact_json(&value);
        assert_eq!(redacted["items"][0]["label"], "keep");
        assert!(redacted["items"][0].get("secret").is_none());
        assert!(redacted.get("access_token").is_none());
        let temp = tempdir().unwrap();
        let bad = temp.path().join("config.json");
        fs::write(&bad, b"raw-secret-in-malformed-json").unwrap();
        let summary = config_summary(&bad);
        assert!(!summary.contains("raw-secret-in-malformed-json"));
        assert!(summary.starts_with("Invalid JSON"));
    }

    #[test]
    fn sensitive_log_line_covers_email_at_sign_bearer_and_key_equals() {
        for line in [
            "contact player@example.test for details",
            "Authorization: Bearer abc123",
            "email=player@example.test",
            "api_key=secret-value",
            "key=secret-value",
        ] {
            assert!(sensitive_log_line(line), "must redact {line:?}");
        }
        assert!(!sensitive_log_line("normal acquisition line"));
    }

    #[test]
    fn sensitive_log_line_redacts_real_emails_but_not_scoped_npm_packages() {
        for line in [
            "tenno@example.com",
            "contact tenno@example.com for help",
            "contact tenno@example.com.",
            "first.last+tag@sub.example.co.uk",
        ] {
            assert!(sensitive_log_line(line), "must redact email line {line:?}");
        }
        for line in [
            "npm install @doctormckay/stdlib",
            "loaded dependency @openwf/cli",
            "resolved node_modules/@openwf/cli",
            "scoped package @doctormckay/stdlib is ready",
        ] {
            assert!(
                !sensitive_log_line(line),
                "must keep scoped package line {line:?}"
            );
        }
    }

    #[test]
    fn support_report_uses_read_only_root_resolution_without_probing_the_saved_root() {
        let temp = tempdir().unwrap();
        let report_root = temp.path().join("report-root");
        fs::create_dir_all(&report_root).unwrap();
        let exe = temp.path().join("installed");
        let local = temp.path().join("local");
        let parent = temp.path().join("writable-parent");
        let saved = parent.join("OpenWF");
        let default = temp.path().join("default-root");
        for directory in [&exe, &local, &parent] {
            fs::create_dir_all(directory).unwrap();
        }
        let preference = local.join("OpenWF-Launcher").join("launcher-location.json");
        fs::create_dir_all(preference.parent().unwrap()).unwrap();
        let json = serde_json::json!({
            "schemaVersion": 1,
            "rootPath": saved.to_string_lossy(),
        });
        fs::write(&preference, serde_json::to_vec(&json).unwrap()).unwrap();
        let environment = crate::paths::RootEnvironment {
            launcher_home: None,
            local_app_data: Some(local.as_os_str().to_owned()),
            exe_dir: Some(exe.clone()),
            current_dir: exe,
            system_drive: Some(std::ffi::OsString::from("C:")),
            default_root: Some(default.clone()),
        };
        let report = super::build_support_report_for_environment(&report_root, None, &environment);
        assert!(report.contains("Active launcher root:"));
        assert!(
            !saved.exists(),
            "support diagnostics must never create the saved root"
        );
        assert!(
            fs::read_dir(&parent).unwrap().flatten().all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .contains("openwf-write-check")),
            "support diagnostics must never create write-probe files"
        );
        assert!(!default.exists());
    }

    #[test]
    fn log_section_caps_each_file_so_chatty_stdout_cannot_starve_error_logs() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let logs = root.join("Launcher/logs");
        let runtime = logs.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(logs.join("launcher.log"), "launcher-error-marker\n").unwrap();
        fs::write(
            runtime.join("sns-service.stderr.log"),
            "sns-stderr-marker\n",
        )
        .unwrap();
        let stdout = (0..200)
            .map(|index| format!("stdout-line-{index:03}\n"))
            .collect::<String>();
        fs::write(runtime.join("sns-service.stdout.log"), stdout).unwrap();

        let section = super::log_section(root);
        assert!(section.contains("launcher-error-marker"));
        assert!(section.contains("sns-stderr-marker"));
        assert_eq!(
            section
                .lines()
                .filter(|line| line.starts_with("stdout-line-"))
                .count(),
            super::REPORT_LOG_LINES_PER_FILE
        );
        assert!(section.contains("stdout-line-199"));
        assert!(!section.contains("stdout-line-000"));
        let launcher_at = section.find("launcher.log").unwrap();
        let stderr_at = section.find("sns-service.stderr.log").unwrap();
        let stdout_at = section.find("sns-service.stdout.log").unwrap();
        assert!(launcher_at < stderr_at && stderr_at < stdout_at);
    }

    #[test]
    fn support_report_includes_optional_services_and_read_only_mods_summary() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = root.join("Games/demo");
        let openwf = instance.join("OpenWF");
        fs::create_dir_all(openwf.join("Scripts/samples")).unwrap();
        fs::create_dir_all(openwf.join("Metadata Patches")).unwrap();
        fs::create_dir_all(root.join("Mods/loadouts")).unwrap();
        fs::create_dir_all(root.join("Mods/items/ui")).unwrap();
        let sha = "a".repeat(64);
        let library = serde_json::json!({
            "schemaVersion": 1,
            "mods": [
                {
                    "id": "ui",
                    "name": "Readable UI",
                    "kind": "metadataPatch",
                    "fileName": "Readable UI.txt",
                    "sha256": sha,
                    "sizeBytes": 12,
                    "addedAt": "2026-01-01T00:00:00Z"
                },
                {
                    "id": "auto-script",
                    "name": "Auto Script",
                    "kind": "script",
                    "fileName": "Auto Script.lua",
                    "sha256": "b".repeat(64),
                    "sizeBytes": 9,
                    "addedAt": "2026-01-01T00:00:00Z"
                },
                {
                    "id": "disabled-script",
                    "name": "Disabled Script",
                    "kind": "script",
                    "fileName": "Disabled Script.lua",
                    "sha256": "c".repeat(64),
                    "sizeBytes": 9,
                    "addedAt": "2026-01-01T00:00:00Z"
                }
            ]
        });
        fs::write(
            root.join("Mods/library.json"),
            serde_json::to_vec(&library).unwrap(),
        )
        .unwrap();
        let loadout = serde_json::json!({
            "schemaVersion": 1,
            "instanceId": "demo",
            "enabledModIds": ["ui", "auto-script"],
            "metadataPatchesEnabled": false,
            "scriptsEnabled": true,
            "autoStartScriptIds": ["auto-script"]
        });
        fs::write(
            root.join("Mods/loadouts/demo.json"),
            serde_json::to_vec(&loadout).unwrap(),
        )
        .unwrap();
        fs::write(
            openwf.join("Client Config.json"),
            br#"{"auto_start_scripts":["samples/Chat Commands.pluto"]}"#,
        )
        .unwrap();
        fs::write(
            openwf.join("Scripts/samples/Chat Commands.pluto"),
            "SCRIPT_BODY_MUST_NOT_APPEAR",
        )
        .unwrap();
        fs::write(
            openwf.join("Metadata Patches/Readable UI.txt"),
            "INSTALLED_MOD_BODY_MUST_NOT_APPEAR",
        )
        .unwrap();
        fs::write(
            root.join("Mods/items/ui/Readable UI.txt"),
            "LIBRARY_MOD_BODY_MUST_NOT_APPEAR",
        )
        .unwrap();

        let report = build_support_report(root, None);
        assert!(report.contains("[Optional services]"));
        assert!(report.contains("Stripped assets: not installed"));
        assert!(report.contains("Chat server: not installed"));
        assert!(report.contains("Hub server: not installed"));
        assert!(report.contains("[Mods summary]"));
        assert!(report.contains("Library mod count: 3"));
        assert!(
            report.contains("Category switches: metadataPatchesEnabled=false, scriptsEnabled=true")
        );
        assert!(
            report
                .contains("Enabled custom mods: Readable UI (metadataPatch), Auto Script (script)")
        );
        assert!(report.contains("Enabled built-in auto-start scripts: Chat Commands"));
        assert!(!report.contains("Disabled Script"));
        for secret in [
            "SCRIPT_BODY_MUST_NOT_APPEAR",
            "INSTALLED_MOD_BODY_MUST_NOT_APPEAR",
            "LIBRARY_MOD_BODY_MUST_NOT_APPEAR",
        ] {
            assert!(!report.contains(secret), "support report leaked {secret}");
        }
    }

    #[test]
    fn support_report_redacts_sensitive_launcher_runtime_log_lines() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let runtime = root.join("Launcher/logs/runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(
            root.join("Launcher/logs/launcher.log"),
            "normal launcher info line\nAuthorization: Bearer launcher-token-secret\npassword=launcher-password-secret\nplayer@example.test\n",
        )
        .unwrap();
        let report = build_support_report(root, None);
        assert!(report.contains("normal launcher info line"));
        assert!(report.contains("[REDACTED sensitive log line]"));
        for secret in [
            "launcher-token-secret",
            "launcher-password-secret",
            "player@example.test",
        ] {
            assert!(!report.contains(secret), "secret leaked: {secret}");
        }
    }
}
