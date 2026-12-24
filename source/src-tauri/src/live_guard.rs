//! Read-only detection of running Warframe client and official-launcher processes.
//!
//! This guard never stops, suspends, signals, or modifies another process. A
//! protected process whose image path cannot be opened is still reported as a
//! name match when its executable name identifies Warframe (x64 or 32-bit).
//! `Launcher.exe` is matched only when its readable image path has a Warframe
//! directory component, so unrelated applications named Launcher.exe are ignored.
//! Managed OpenWF game processes under `<launcher-root>\Games\` are tagged
//! separately from external/live processes.

use serde::Serialize;
use std::mem::size_of;
use std::path::Path;
use thiserror::Error;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

/// A running process whose executable name matches the live Warframe client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningWarframe {
    pub pid: u32,
    pub executable_name: String,
    /// Full image path when Windows permits a query; never inferred from name.
    pub image_path: Option<String>,
    /// True only when the readable image path is inside this launcher's
    /// `Games` directory. Unreadable paths are treated as external.
    pub managed_instance: bool,
}

/// JSON view returned to the launcher UI before any service or game start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveGuardView {
    pub clear: bool,
    pub processes: Vec<RunningWarframe>,
}

#[derive(Debug, Error)]
pub enum LiveGuardError {
    #[error("Windows could not enumerate running processes: {0}")]
    Enumeration(#[source] std::io::Error),
}

/// Match Warframe's live x64 or 32-bit client names by executable name.
pub(crate) fn is_live_warframe_executable_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("Warframe.x64")
        || trimmed.eq_ignore_ascii_case("Warframe.x64.exe")
        || trimmed.eq_ignore_ascii_case("Warframe")
        || trimmed.eq_ignore_ascii_case("Warframe.exe")
}

fn is_launcher_executable_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("Launcher") || trimmed.eq_ignore_ascii_case("Launcher.exe")
}

/// The official launcher is only recognized when the readable image path has
/// a directory component naming Warframe. The executable filename itself does
/// not count, so `D:\Apps\Other\Launcher.exe` is never flagged.
pub(crate) fn is_warframe_launcher_path(image_path: &str) -> bool {
    let normalized = image_path.replace('/', "\\");
    let mut parts: Vec<&str> = normalized
        .split('\\')
        .filter(|part| !part.is_empty())
        .collect();
    let Some(file_name) = parts.pop() else {
        return false;
    };
    if !is_launcher_executable_name(file_name) {
        return false;
    }
    parts
        .iter()
        .any(|part| part.to_ascii_lowercase().contains("warframe"))
}

fn normalized_windows_path(path: &str) -> String {
    let mut normalized = path.replace('/', "\\");
    if normalized
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        if let Some(rest) = normalized.get(8..) {
            normalized = format!(r"\\{rest}");
        }
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        normalized = rest.to_owned();
    }
    normalized.trim_end_matches('\\').to_ascii_lowercase()
}

/// A managed process is identified by the launcher root boundary, not just by
/// an executable name. Other OpenWF roots and official game folders remain
/// external/live for this launcher instance.
pub(crate) fn is_managed_instance_path(image_path: &str, launcher_root: &Path) -> bool {
    let image = normalized_windows_path(image_path);
    let root = normalized_windows_path(&launcher_root.to_string_lossy());
    if root.is_empty() {
        return false;
    }
    let prefix = format!("{root}\\games\\");
    image.starts_with(&prefix) && image.len() > prefix.len()
}

pub(crate) fn is_monitored_process(name: &str, image_path: Option<&str>) -> bool {
    if is_live_warframe_executable_name(name) {
        return true;
    }
    is_launcher_executable_name(name) && image_path.is_some_and(is_warframe_launcher_path)
}

/// Human-readable process list for launch errors (executable name and PID
/// only, never Rust debug formatting).
pub(crate) fn describe_running_warframes(processes: &[RunningWarframe]) -> String {
    processes
        .iter()
        .map(|process| format!("{} (PID {})", process.executable_name, process.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

fn decode_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn image_path(pid: u32) -> Option<String> {
    // SAFETY: pid is a snapshot value; the returned handle is checked against
    // null and closed exactly once. Buffers are valid for the duration of the
    // calls and lengths are expressed in UTF-16 elements.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length);
        CloseHandle(handle);
        if ok == 0 || length == 0 {
            None
        } else {
            buffer.truncate(length as usize);
            Some(String::from_utf16_lossy(&buffer))
        }
    }
}

fn running_warframe_processes_with_root(
    launcher_root: Option<&Path>,
) -> Result<Vec<RunningWarframe>, LiveGuardError> {
    // SAFETY: all Win32 handles are checked and closed on every normal path.
    // PROCESSENTRY32W is initialized with its required dwSize before iteration.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(LiveGuardError::Enumeration(std::io::Error::last_os_error()));
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..std::mem::zeroed()
        };
        let mut matches = Vec::new();
        if Process32FirstW(snapshot, &mut entry) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(snapshot);
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(Vec::new())
            } else {
                Err(LiveGuardError::Enumeration(error))
            };
        }
        loop {
            let name = decode_wide(&entry.szExeFile);
            if is_live_warframe_executable_name(&name) || is_launcher_executable_name(&name) {
                let full_path = image_path(entry.th32ProcessID);
                if is_monitored_process(&name, full_path.as_deref()) {
                    let managed_instance = launcher_root.is_some_and(|root| {
                        full_path
                            .as_deref()
                            .is_some_and(|image| is_managed_instance_path(image, root))
                    });
                    matches.push(RunningWarframe {
                        pid: entry.th32ProcessID,
                        executable_name: name,
                        image_path: full_path,
                        managed_instance,
                    });
                }
            }
            if Process32NextW(snapshot, &mut entry) == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                    CloseHandle(snapshot);
                    return Err(LiveGuardError::Enumeration(error));
                }
                break;
            }
        }
        CloseHandle(snapshot);
        Ok(matches)
    }
}

/// Enumerate running processes matching the live client without a launcher root
/// classification. Used by diagnostics that do not know the active root.
pub fn running_warframe_processes() -> Result<Vec<RunningWarframe>, LiveGuardError> {
    running_warframe_processes_with_root(None)
}

/// Return only processes outside `<launcher-root>\Games\`; these are the
/// external/live processes that must block an OpenWF launch.
pub fn running_external_warframe_processes(
    launcher_root: &Path,
) -> Result<Vec<RunningWarframe>, LiveGuardError> {
    Ok(running_warframe_processes_with_root(Some(launcher_root))?
        .into_iter()
        .filter(|process| !process.managed_instance)
        .collect())
}

/// Tauri command used before starting OpenWF services or the archived client.
/// Errors are deliberately fail-closed: callers must not launch if enumeration
/// fails, because a running protected game process might have been missed.
#[tauri::command]
pub fn check_live_warframe(
    paths: tauri::State<'_, std::sync::Arc<crate::session_service::AppPaths>>,
) -> Result<LiveGuardView, String> {
    let root = paths.root();
    let processes =
        running_warframe_processes_with_root(Some(&root)).map_err(|error| error.to_string())?;
    let clear = processes.iter().all(|process| process.managed_instance);
    Ok(LiveGuardView { clear, processes })
}

#[cfg(test)]
mod tests {
    use super::{
        RunningWarframe, describe_running_warframes, is_live_warframe_executable_name,
        is_managed_instance_path, is_monitored_process, is_warframe_launcher_path,
    };
    use std::path::Path;

    #[test]
    fn matches_x64_and_32_bit_client_names_only() {
        assert!(is_live_warframe_executable_name("Warframe.x64.exe"));
        assert!(is_live_warframe_executable_name("warframe.X64"));
        assert!(is_live_warframe_executable_name("Warframe.exe"));
        assert!(is_live_warframe_executable_name("warframe"));
        assert!(!is_live_warframe_executable_name("Warframe.x64.exe.bak"));
        assert!(!is_live_warframe_executable_name("SpaceNinjaServer.exe"));
        assert!(!is_live_warframe_executable_name("Warframe Launcher"));
        assert!(!is_live_warframe_executable_name(""));
    }

    #[test]
    fn launcher_matches_only_with_a_readable_warframe_path() {
        assert!(is_warframe_launcher_path(
            r"C:\SteamLibrary\steamapps\common\Warframe\Launcher.exe"
        ));
        assert!(is_warframe_launcher_path(
            r"E:\Games\Warframe Launcher\Tools\Launcher.exe"
        ));
        assert!(!is_warframe_launcher_path(r"D:\Apps\Other\Launcher.exe"));
        assert!(!is_warframe_launcher_path(r"D:\Launcher.exe"));
        assert!(!is_warframe_launcher_path(r"C:\Warframe\NotLauncher.exe"));
        assert!(is_monitored_process(
            "Launcher.exe",
            Some(r"C:\Warframe\Launcher.exe")
        ));
        assert!(!is_monitored_process("Launcher.exe", None));
        assert!(!is_monitored_process(
            "Other.exe",
            Some(r"C:\Warframe\Launcher.exe")
        ));
        assert!(is_monitored_process("Warframe.exe", None));
    }

    #[test]
    fn managed_instance_paths_require_this_launcher_games_boundary() {
        let root = Path::new(r"E:\OpenWF Launcher");
        assert!(is_managed_instance_path(
            r"e:\openwf launcher\Games\41.0.7\Warframe.x64.exe",
            root
        ));
        assert!(!is_managed_instance_path(
            r"E:\Other Launcher\Games\41.0.7\Warframe.x64.exe",
            root
        ));
        assert!(!is_managed_instance_path(
            r"E:\OpenWF Launcher\Games-other\Warframe.x64.exe",
            root
        ));
        assert!(!is_managed_instance_path(
            r"C:\SteamLibrary\steamapps\common\Warframe\Warframe.x64.exe",
            root
        ));
        assert!(is_managed_instance_path(
            r"\\?\E:\OpenWF Launcher\Games\41.0.7\Warframe.x64.exe",
            root
        ));
        assert!(is_managed_instance_path(
            r"\\?\unc\localhost\E$\openwf launcher\Games\41.0.7\Warframe.x64.exe",
            Path::new(r"\\localhost\E$\OpenWF Launcher")
        ));
        assert!(is_managed_instance_path(
            r"e:\openwf launcher\Games\41.0.7\Warframe.x64.exe",
            Path::new(r"\\?\E:\OpenWF Launcher")
        ));
    }

    #[test]
    fn launch_error_description_uses_names_and_pids_not_debug_dumps() {
        let description = describe_running_warframes(&[
            RunningWarframe {
                pid: 4242,
                executable_name: "Warframe.x64.exe".to_owned(),
                image_path: None,
                managed_instance: false,
            },
            RunningWarframe {
                pid: 77,
                executable_name: "Launcher.exe".to_owned(),
                image_path: Some(r"C:\Warframe\Launcher.exe".to_owned()),
                managed_instance: false,
            },
        ]);
        assert_eq!(
            description,
            "Warframe.x64.exe (PID 4242), Launcher.exe (PID 77)"
        );
        assert!(!description.contains("RunningWarframe {"));
    }
}
