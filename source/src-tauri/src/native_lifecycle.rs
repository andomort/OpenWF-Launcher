//! Native Windows guards for fatal startup errors and single-instance startup.

use std::path::Path;

#[cfg(windows)]
use std::ffi::c_void;

pub(crate) const APP_TITLE: &str = "OpenWF-Launcher";

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub(crate) fn mutex_name_for_root(root: &Path, needs_setup: bool) -> String {
    if needs_setup {
        return r"Local\OpenWF-Launcher-Unconfigured".to_owned();
    }
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut normalized = canonical.to_string_lossy().replace('/', "\\");
    if let Some(stripped) = normalized.strip_prefix(r"\\?\") {
        normalized = stripped.to_owned();
    }
    let normalized = normalized.to_ascii_lowercase();
    format!(
        r"Local\OpenWF-Launcher-{:016x}",
        fnv1a64(normalized.as_bytes())
    )
}

pub(crate) fn startup_failure_message(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    let webview_failure = lower.contains("webview2") || lower.contains("webview 2");
    let mut message = format!("{APP_TITLE} could not start.\n\n{detail}");
    if webview_failure {
        message.push_str(
            "\n\nThis usually means Microsoft Edge WebView2 Runtime is missing or damaged. Install Microsoft Edge WebView2 Runtime from Microsoft, then start OpenWF-Launcher again.",
        );
    } else {
        message.push_str(
            "\n\nCheck that the launcher folder is writable and that no security software blocked startup. You can run the launcher again after resolving the problem.",
        );
    }
    message
}

pub(crate) fn show_message_box(title: &str, message: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        fn wide(value: &str) -> Vec<u16> {
            std::ffi::OsStr::new(value)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }
        let title = wide(title);
        let message = wide(message);
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {message}");
    }
}

pub(crate) fn show_startup_failure(detail: &str) {
    show_message_box(APP_TITLE, &startup_failure_message(detail));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SingleInstanceError {
    AlreadyRunning,
    Failed(String),
}

pub(crate) struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: *mut c_void,
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
pub(crate) fn acquire_named_mutex(name: &str) -> Result<SingleInstanceGuard, SingleInstanceError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let wide: Vec<u16> = std::ffi::OsStr::new(name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    let error = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(SingleInstanceError::Failed(format!(
            "CreateMutexW failed: {}",
            std::io::Error::from_raw_os_error(error as i32)
        )));
    }
    if error == ERROR_ALREADY_EXISTS {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(handle);
        }
        return Err(SingleInstanceError::AlreadyRunning);
    }
    Ok(SingleInstanceGuard { handle })
}

#[cfg(not(windows))]
pub(crate) fn acquire_named_mutex(_name: &str) -> Result<SingleInstanceGuard, SingleInstanceError> {
    Ok(SingleInstanceGuard {})
}

pub(crate) fn acquire_for_launcher(
    root: &Path,
    needs_setup: bool,
) -> Result<SingleInstanceGuard, SingleInstanceError> {
    acquire_named_mutex(&mutex_name_for_root(root, needs_setup))
}

#[cfg(test)]
mod tests {
    use super::{
        SingleInstanceError, acquire_for_launcher, acquire_named_mutex, mutex_name_for_root,
        startup_failure_message,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_NAME: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn mutex_name_is_fixed_while_unconfigured_and_keyed_by_canonical_root() {
        let base = std::env::temp_dir().join(format!(
            "openwf-mutex-name-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let first = mutex_name_for_root(&base, false);
        let first_again = mutex_name_for_root(&base, false);
        assert_eq!(first, first_again);
        assert!(first.starts_with(r"Local\OpenWF-Launcher-"));
        let other = base.join("different");
        std::fs::create_dir_all(&other).unwrap();
        assert_ne!(first, mutex_name_for_root(&other, false));
        assert_eq!(
            mutex_name_for_root(&base, true),
            r"Local\OpenWF-Launcher-Unconfigured"
        );
        assert_eq!(
            mutex_name_for_root(&other, true),
            mutex_name_for_root(&base, true)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn single_instance_mutex_reports_conflict_and_releases_on_drop() {
        let unique = NEXT_NAME.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            r"Local\OpenWF-Launcher-Test-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            unique
        );
        let first = acquire_named_mutex(&name).expect("first acquisition succeeds");
        assert_eq!(
            acquire_named_mutex(&name).err(),
            Some(SingleInstanceError::AlreadyRunning),
            "a second launcher process for the same root must be refused"
        );
        drop(first);
        let reacquired = acquire_named_mutex(&name).expect("mutex is released with the guard");
        drop(reacquired);
    }

    #[test]
    fn startup_failure_message_includes_webview2_hint_only_when_relevant() {
        let webview = startup_failure_message("failed to create WebView2 controller");
        assert!(webview.contains("Microsoft Edge WebView2 Runtime"));
        assert!(webview.contains("failed to create WebView2 controller"));
        let other = startup_failure_message("catalog initialization failed");
        assert!(!other.contains("WebView2 Runtime"));
        assert!(other.contains("catalog initialization failed"));
        assert!(other.contains("writable"));
    }

    #[test]
    fn default_window_capability_allows_destroy() {
        let capabilities = include_str!("../capabilities/default.json");
        assert!(
            capabilities.contains("\"core:window:allow-destroy\""),
            "onCloseRequested destroys the window through plugin:window|destroy and requires core:window:allow-destroy"
        );
        assert!(
            !capabilities.contains("\"core:window:allow-close\""),
            "close requests are handled by onCloseRequested, so the unused window-close permission must stay removed"
        );
    }

    #[cfg(windows)]
    #[test]
    fn launcher_guard_uses_root_keyed_names_and_windows_create_mutex() {
        let base = std::env::temp_dir().join(format!(
            "openwf-launcher-guard-test-{}-{}",
            std::process::id(),
            NEXT_NAME.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&base).unwrap();
        let first = acquire_for_launcher(&base, false).expect("first guard");
        assert!(matches!(
            acquire_for_launcher(&base, false),
            Err(SingleInstanceError::AlreadyRunning)
        ));
        drop(first);
        let _ = std::fs::remove_dir_all(&base);
    }
}
