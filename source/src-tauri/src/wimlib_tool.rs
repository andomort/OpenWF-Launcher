//! Pinned, non-elevated WIM handler acquired inside `Launcher\tools\wimlib`.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::CREATE_NO_WINDOW;
use crate::cancel::CancelFlag;
use crate::download::{DownloadRequest, download};
use crate::install_service::sha256_file;
use crate::layout::LauncherLayout;
use crate::toolchain::load_toolchain_policy;

#[derive(Debug, Clone)]
pub struct WimlibPaths {
    pub executable: PathBuf,
    pub library: PathBuf,
}

#[derive(Debug, Clone)]
pub struct WimlibToolError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

fn error(code: &'static str, message: impl Into<String>, retryable: bool) -> WimlibToolError {
    WimlibToolError {
        code,
        message: message.into(),
        retryable,
    }
}

fn digest_matches(path: &Path, expected: &str) -> bool {
    path.is_file() && sha256_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
}

/// Acquire and verify the WIM handler. The archive stays under
/// `Launcher\tools\wimlib` for audit/resume; extraction uses the already
/// installed 7-Zip handler.
pub async fn ensure_wimlib(
    root: &Path,
    seven_zip: &Path,
    cancel: Option<&CancelFlag>,
) -> Result<WimlibPaths, WimlibToolError> {
    let policy = load_toolchain_policy()
        .map_err(|failure| error("wimlib_policy_invalid", failure.to_string(), false))?;
    let layout = LauncherLayout::new(root);
    let archive = layout
        .resolve_root_relative(&policy.wimlib.archive.destination)
        .map_err(|message| error("wimlib_policy_invalid", message, false))?;
    let unpacked = layout
        .resolve_root_relative(&policy.wimlib.extract_directory)
        .map_err(|message| error("wimlib_policy_invalid", message, false))?;
    let executable = unpacked.join(&policy.wimlib.executable.file_name);
    let library = unpacked.join(&policy.wimlib.library.file_name);
    if digest_matches(&executable, &policy.wimlib.executable.sha256)
        && digest_matches(&library, &policy.wimlib.library.sha256)
    {
        return Ok(WimlibPaths {
            executable,
            library,
        });
    }
    if !seven_zip.is_file() {
        return Err(error(
            "seven_zip_missing",
            "The maintained 7-Zip handler is missing.",
            false,
        ));
    }
    crate::toolchain::verify_seven_zip_tool(seven_zip).map_err(|message| {
        error(
            "seven_zip_integrity_failed",
            format!("The maintained 7-Zip handler failed integrity verification: {message}"),
            false,
        )
    })?;
    let request = DownloadRequest {
        url: policy.wimlib.archive.url.clone(),
        destination: archive.clone(),
        expected_size: Some(policy.wimlib.archive.size_bytes),
        expected_sha256: Some(policy.wimlib.archive.sha256.clone()),
    };
    download(&request, cancel, |_| {})
        .await
        .map_err(|failure| {
            if failure.is_cancelled() {
                return error(
                    "wimlib_acquisition_cancelled",
                    "WIM handler acquisition was cancelled.",
                    false,
                );
            }
            error(
                "wimlib_acquisition_failed",
                format!("Could not acquire the pinned WIM handler: {failure}"),
                failure.retryable,
            )
        })?;
    std::fs::create_dir_all(&unpacked).map_err(|failure| {
        error(
            "wimlib_extraction_failed",
            format!("Could not create the WIM handler directory: {failure}"),
            true,
        )
    })?;
    let output = Command::new(seven_zip)
        .args(["x"])
        .arg(&archive)
        .arg(format!("-o{}", unpacked.display()))
        .args(["-y", "-bb0"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|failure| {
            error(
                "wimlib_extraction_failed",
                format!("Could not start WIM handler extraction: {failure}"),
                true,
            )
        })?;
    if !output.status.success() {
        return Err(error(
            "wimlib_extraction_failed",
            format!(
                "7-Zip could not unpack the pinned WIM handler: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            true,
        ));
    }
    if !digest_matches(&executable, &policy.wimlib.executable.sha256) {
        return Err(error(
            "wimlib_digest_mismatch",
            "The extracted WIM handler executable does not match its pinned digest.",
            false,
        ));
    }
    if !digest_matches(&library, &policy.wimlib.library.sha256) {
        return Err(error(
            "wimlib_digest_mismatch",
            "The extracted WIM handler library does not match its pinned digest.",
            false,
        ));
    }
    Ok(WimlibPaths {
        executable,
        library,
    })
}
