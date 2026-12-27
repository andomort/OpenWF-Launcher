//! Strictly allowlisted external links for official OpenWF and project pages.
//!
//! The frontend sends an enum variant, never an arbitrary URL. Each variant
//! maps to one compile-time HTTPS destination, which is handed to Windows'
//! standard browser handler without shell parsing or interpolation.

use serde::Deserialize;

use crate::session_service::SessionCommandError;

const OPENWF_WEBSITE_URL: &str = "https://openwf.io/";
const OPENWF_DISCORD_INVITE_URL: &str = "https://discord.gg/PNNZ3asUuY";
const GITHUB_REPOSITORY_URL: &str = "https://github.com/andomort/OpenWF-Launcher";
const LAUNCHER_GUIDE_URL: &str = "https://github.com/andomort/OpenWF-Launcher/blob/main/GUIDE.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ExternalLinkTarget {
    #[serde(rename = "openwfWebsite")]
    OpenwfWebsite,
    #[serde(rename = "openwfDiscord")]
    OpenwfDiscord,
    #[serde(rename = "githubRepo")]
    GithubRepo,
    #[serde(rename = "launcherGuide")]
    LauncherGuide,
}

impl ExternalLinkTarget {
    pub(crate) const fn url(self) -> &'static str {
        match self {
            Self::OpenwfWebsite => OPENWF_WEBSITE_URL,
            Self::OpenwfDiscord => OPENWF_DISCORD_INVITE_URL,
            Self::GithubRepo => GITHUB_REPOSITORY_URL,
            Self::LauncherGuide => LAUNCHER_GUIDE_URL,
        }
    }
}

#[cfg(windows)]
fn open_url_in_default_browser(url: &str) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let verb = wide(OsStr::new("open"));
    let destination = wide(OsStr::new(url));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            destination.as_ptr(),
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
fn open_url_in_default_browser(_url: &str) -> Result<(), String> {
    Err("Opening external links is supported on Windows only.".to_owned())
}

fn open_external_link_with<F>(
    target: ExternalLinkTarget,
    opener: F,
) -> Result<(), SessionCommandError>
where
    F: FnOnce(&str) -> Result<(), String>,
{
    opener(target.url()).map_err(|detail| SessionCommandError {
        code: "external_link_open_failed".to_owned(),
        message: "Windows couldn’t open that link in your default browser.".to_owned(),
        detail: Some(detail),
        retryable: true,
        requires_elevation: false,
        port_conflict: None,
        missing_prerequisites: None,
    })
}

/// Open one of the four official community/repository/guide links in the user's
/// default browser. No caller-provided URL or shell text is accepted.
#[tauri::command]
pub fn open_external_link(target: ExternalLinkTarget) -> Result<(), SessionCommandError> {
    open_external_link_with(target, open_url_in_default_browser)
}

#[cfg(test)]
mod tests {
    use super::{
        ExternalLinkTarget, GITHUB_REPOSITORY_URL, LAUNCHER_GUIDE_URL, open_external_link_with,
    };
    use std::cell::RefCell;

    #[test]
    fn maps_each_external_target_to_its_exact_allowlisted_url() {
        assert_eq!(
            ExternalLinkTarget::OpenwfWebsite.url(),
            "https://openwf.io/"
        );
        assert_eq!(
            ExternalLinkTarget::OpenwfDiscord.url(),
            "https://discord.gg/PNNZ3asUuY"
        );
        assert_eq!(
            ExternalLinkTarget::GithubRepo.url(),
            "https://github.com/andomort/OpenWF-Launcher"
        );
        assert_eq!(ExternalLinkTarget::GithubRepo.url(), GITHUB_REPOSITORY_URL);
        assert_eq!(
            ExternalLinkTarget::LauncherGuide.url(),
            "https://github.com/andomort/OpenWF-Launcher/blob/main/GUIDE.md"
        );
        assert_eq!(ExternalLinkTarget::LauncherGuide.url(), LAUNCHER_GUIDE_URL);
    }

    #[test]
    fn deserializes_only_frontend_target_names_not_arbitrary_urls() {
        for (wire_name, target) in [
            ("openwfWebsite", ExternalLinkTarget::OpenwfWebsite),
            ("openwfDiscord", ExternalLinkTarget::OpenwfDiscord),
            ("githubRepo", ExternalLinkTarget::GithubRepo),
            ("launcherGuide", ExternalLinkTarget::LauncherGuide),
        ] {
            assert_eq!(
                serde_json::from_str::<ExternalLinkTarget>(&format!("\"{wire_name}\"")).unwrap(),
                target
            );
        }
        assert!(serde_json::from_str::<ExternalLinkTarget>("\"unknownTarget\"").is_err());
        assert!(serde_json::from_str::<ExternalLinkTarget>("\"https://example.com/\"").is_err());
    }

    #[test]
    fn passes_the_enum_destination_to_the_browser_handler() {
        let opened = RefCell::new(Vec::new());
        for target in [
            ExternalLinkTarget::OpenwfWebsite,
            ExternalLinkTarget::OpenwfDiscord,
            ExternalLinkTarget::GithubRepo,
            ExternalLinkTarget::LauncherGuide,
        ] {
            open_external_link_with(target, |url| {
                opened.borrow_mut().push(url.to_owned());
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(
            opened.into_inner(),
            [
                "https://openwf.io/",
                "https://discord.gg/PNNZ3asUuY",
                "https://github.com/andomort/OpenWF-Launcher",
                "https://github.com/andomort/OpenWF-Launcher/blob/main/GUIDE.md",
            ]
        );
    }

    #[test]
    fn browser_handler_failure_is_reported_without_changing_the_destination() {
        let error = open_external_link_with(ExternalLinkTarget::OpenwfDiscord, |_| {
            Err("No application is associated with this URL.".to_owned())
        })
        .unwrap_err();
        assert_eq!(error.code, "external_link_open_failed");
        assert!(error.retryable);
        assert_eq!(
            error.detail.as_deref(),
            Some("No application is associated with this URL.")
        );
    }
}
