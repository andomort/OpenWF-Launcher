//! Sub-second repair of small, explicitly named critical files.
//!
//! Nothing here walks or hashes the game's `Cache.Windows` / `.cache` trees.
//! Runtime verification hashes only the sealed runtime manifest entries; the
//! game entry is touched only when the manifest says Sideloadify is required.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use openwf_core::runtime::merge_local_client_config;
use serde::Serialize;
use tauri::State;

use crate::bootstrapper_updates::{
    BootstrapperState, deploy_verified_file, load_state, verified_cached_dll,
    verified_cached_hotfix,
};
use crate::file_ops::atomic_write;
use crate::installed_manifest::{
    load_manifest, update_bootstrapper_record, update_executable_record, update_hotfix_record,
    update_recorded_file,
};
use crate::jobs::JobManager;
use crate::layout::LauncherLayout;
use crate::runtime_manifest::verify_runtime;
use crate::runtime_provision::{sha256_file, verify_sha256};
use crate::server_data::read_configured_ports;
use crate::session_service::{
    AppPaths, SessionCommandError, SessionManager, ensure_configured, validate_instance_id,
};
use crate::toolchain::load_toolchain_policy;
use crate::update_service::MAINTENANCE_LOCK;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairAction {
    pub component: String,
    /// restored, removed, regenerated, transformed, verified, or failed.
    pub action: String,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickRepairReceipt {
    pub instance_id: String,
    pub elapsed_ms: u64,
    pub ok: bool,
    pub actions: Vec<RepairAction>,
    pub warnings: Vec<String>,
    pub quarantine_likely: bool,
    pub quarantine_files: Vec<String>,
    /// Critical files restored from verified cache and still hash-verified.
    pub restored_files: Vec<String>,
    /// Critical files whose restore failed or did not remain hash-verified.
    pub unresolved_files: Vec<String>,
    pub guidance: Option<String>,
}

fn action(
    receipt: &mut QuickRepairReceipt,
    component: &str,
    action: &str,
    path: &Path,
    detail: impl Into<String>,
) {
    receipt.actions.push(RepairAction {
        component: component.to_owned(),
        action: action.to_owned(),
        path: path.to_string_lossy().into_owned(),
        detail: detail.into(),
    });
}

fn warn(receipt: &mut QuickRepairReceipt, message: impl Into<String>) {
    receipt.ok = false;
    receipt.warnings.push(message.into());
}

fn is_missing(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn note_quarantine(receipt: &mut QuickRepairReceipt, file: &str) {
    if !receipt.quarantine_files.iter().any(|item| item == file) {
        receipt.quarantine_files.push(file.to_owned());
    }
    receipt.quarantine_likely = true;
}

fn note_restored(receipt: &mut QuickRepairReceipt, file: &str) {
    receipt.unresolved_files.retain(|item| item != file);
    if !receipt.restored_files.iter().any(|item| item == file) {
        receipt.restored_files.push(file.to_owned());
    }
}

fn note_unresolved(receipt: &mut QuickRepairReceipt, file: &str) {
    receipt.restored_files.retain(|item| item != file);
    if !receipt.unresolved_files.iter().any(|item| item == file) {
        receipt.unresolved_files.push(file.to_owned());
    }
}

fn matches_digest(path: &Path, expected: &str) -> bool {
    sha256_file(path)
        .map(|actual| actual.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn repair_game_executable(
    receipt: &mut QuickRepairReceipt,
    instance: &Path,
    executable_name: &str,
) {
    let executable = instance.join(executable_name);
    match fs::symlink_metadata(&executable) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(&executable, &metadata) =>
        {
            action(
                receipt,
                "game",
                "verified",
                &executable,
                "Game executable exists; full game assets were not scanned.",
            );
        }
        Ok(_) => warn(
            receipt,
            format!("{executable_name} is not a normal file. Reinstall the build to restore it."),
        ),
        Err(error) => warn(
            receipt,
            format!(
                "{executable_name} is missing or unreadable ({error}). Reinstall the build to restore it."
            ),
        ),
    }
}

fn repair_sideloadify_transform(
    receipt: &mut QuickRepairReceipt,
    root: &Path,
    instance: &Path,
    executable_name: &str,
    required: bool,
    tool_path: &Path,
) {
    if !required {
        return;
    }
    let executable = instance.join(executable_name);
    if !executable.is_file() {
        return;
    }
    let policy = match load_toolchain_policy() {
        Ok(policy) => policy,
        Err(error) => {
            warn(
                receipt,
                format!("Sideloadify policy is unavailable: {error}"),
            );
            return;
        }
    };
    if verify_sha256(
        tool_path,
        &policy.sideloadify.sha256,
        "Sideloadify executable",
    )
    .is_err()
    {
        warn(
            receipt,
            format!(
                "Sideloadify could not re-apply the import transform because {} is missing or modified.",
                tool_path.display()
            ),
        );
        return;
    }
    let mut command = Command::new(tool_path);
    command
        .arg(&executable)
        .current_dir(instance)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            warn(receipt, format!("Sideloadify could not run: {error}"));
            return;
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let transformed = stdout.contains("has successfully been sideloadified.");
    let already = stdout.contains("seems to already be sideloadified.");
    if !output.status.success() || (!transformed && !already) {
        warn(
            receipt,
            format!(
                "Sideloadify did not confirm the import transform (status {}): {}",
                output.status,
                stdout.trim()
            ),
        );
        return;
    }
    if transformed {
        match (fs::metadata(&executable), sha256_file(&executable)) {
            (Ok(metadata), Ok(digest)) => {
                if let Err(error) = update_executable_record(instance, metadata.len(), &digest) {
                    warn(
                        receipt,
                        format!("Could not update the executable integrity record: {error}"),
                    );
                } else {
                    action(
                        receipt,
                        "sideloadify",
                        "transformed",
                        &executable,
                        "Re-applied the official Sideloadify import transform and updated its record.",
                    );
                }
            }
            (Err(error), _) => warn(
                receipt,
                format!("Sideloadify succeeded but the executable could not be recorded: {error}"),
            ),
            (_, Err(error)) => warn(
                receipt,
                format!("Sideloadify succeeded but the executable could not be recorded: {error}"),
            ),
        }
    } else {
        action(
            receipt,
            "sideloadify",
            "verified",
            &executable,
            "Sideloadify confirmed that the executable is already patched.",
        );
    }
    let _ = root;
}

fn repair_special_runtime(
    receipt: &mut QuickRepairReceipt,
    root: &Path,
    instance: &Path,
    runtime: &crate::user_install_import::SpecialRuntime,
) -> (bool, Option<u64>) {
    let cached = crate::user_install_import::verified_special_runtime_files(root, runtime);
    let mut ok = true;
    let mut dll_size = None;
    for (index, file) in runtime.files.iter().enumerate() {
        let target = instance.join(&file.name);
        let missing_before = is_missing(&target);
        let target_ok = matches_digest(&target, &file.sha256);
        if missing_before {
            note_quarantine(receipt, &file.name);
        }
        if target_ok {
            action(
                receipt,
                "legacy_runtime",
                "verified",
                &target,
                format!("{} matches the pinned release.", file.name),
            );
        } else {
            if !missing_before {
                note_quarantine(receipt, &file.name);
            }
            match &cached {
                Ok(paths) => {
                    let cached_path = &paths[index].0;
                    match deploy_verified_file(cached_path, &target, &file.sha256) {
                        Ok(_) => {
                            action(
                                receipt,
                                "legacy_runtime",
                                "restored",
                                &target,
                                format!(
                                    "Restored {} from the verified {} cache.",
                                    file.name, runtime.label
                                ),
                            );
                            note_restored(receipt, &file.name);
                            if let Err(error) = update_recorded_file(
                                instance,
                                &file.name,
                                file.size_bytes,
                                &file.sha256,
                            ) {
                                warn(
                                    receipt,
                                    format!(
                                        "{} was restored but its integrity record could not be updated: {error}",
                                        file.name
                                    ),
                                );
                            }
                        }
                        Err(error) => {
                            note_quarantine(receipt, &file.name);
                            note_unresolved(receipt, &file.name);
                            warn(
                                receipt,
                                format!("{} could not be restored: {error}", file.name),
                            );
                            ok = false;
                        }
                    }
                }
                Err(error) => {
                    note_quarantine(receipt, &file.name);
                    note_unresolved(receipt, &file.name);
                    warn(
                        receipt,
                        format!(
                            "Verified {} cache is unavailable, so {} could not be verified or restored: {error}",
                            runtime.label, file.name
                        ),
                    );
                    ok = false;
                }
            }
        }
        if !matches_digest(&target, &file.sha256) {
            ok = false;
            note_unresolved(receipt, &file.name);
        }
        if runtime
            .bootstrapper_dll
            .as_deref()
            .is_some_and(|dll| file.name.eq_ignore_ascii_case(dll))
        {
            dll_size = Some(file.size_bytes);
        }
    }
    (ok, dll_size)
}

fn repair_bootstrapper(
    receipt: &mut QuickRepairReceipt,
    root: &Path,
    instance: &Path,
    dll_name: &str,
    state: Result<BootstrapperState, String>,
) -> (bool, Option<u64>) {
    let target = instance.join(dll_name);
    let missing_before = is_missing(&target);
    if missing_before {
        note_quarantine(receipt, dll_name);
    }
    let state = match state {
        Ok(state) => state,
        Err(error) => {
            if missing_before {
                note_unresolved(receipt, dll_name);
            }
            warn(
                receipt,
                format!("Bootstrapper state is unreadable: {error}"),
            );
            return (false, None);
        }
    };
    match verified_cached_dll(root, &state) {
        Ok((cached_dll, size)) => {
            if matches_digest(&target, &state.sha256) {
                action(
                    receipt,
                    "bootstrapper",
                    "verified",
                    &target,
                    "Bootstrapper DLL matches the cached release.",
                );
            } else {
                // Missing and altered managed DLLs are restored from verified
                // cache. Only a restore that fails or cannot stay verified is
                // marked unresolved for retry guidance.
                note_quarantine(receipt, dll_name);
                let detail = if missing_before {
                    "Restored the missing Bootstrapper DLL from the verified cache."
                } else {
                    "Restored the modified Bootstrapper DLL from the verified cache."
                };
                let restored =
                    deploy_verified_file(&cached_dll, &target, &state.sha256).and_then(|_| {
                        if matches_digest(&target, &state.sha256) {
                            Ok(())
                        } else {
                            Err("DLL failed verification immediately after restore".to_owned())
                        }
                    });
                match restored {
                    Ok(()) => {
                        action(receipt, "bootstrapper", "restored", &target, detail);
                        note_restored(receipt, dll_name);
                        if update_bootstrapper_record(instance, dll_name, size, &state.sha256)
                            .is_err()
                        {
                            warn(
                                receipt,
                                "Bootstrapper was restored but its integrity record could not be updated.",
                            );
                        }
                    }
                    Err(error) => {
                        note_quarantine(receipt, dll_name);
                        note_unresolved(receipt, dll_name);
                        warn(
                            receipt,
                            format!("Bootstrapper DLL could not be restored: {error}"),
                        );
                    }
                }
            }
            (matches_digest(&target, &state.sha256), Some(size))
        }
        Err(error) => {
            warn(
                receipt,
                format!(
                    "Cached Bootstrapper is unavailable, so {dll_name} could not be verified or restored: {error}"
                ),
            );
            if missing_before || !matches_digest(&target, &state.sha256) {
                note_quarantine(receipt, dll_name);
                note_unresolved(receipt, dll_name);
            }
            (false, None)
        }
    }
}

fn repair_hotfix(
    receipt: &mut QuickRepairReceipt,
    root: &Path,
    instance: &Path,
    state: &BootstrapperState,
) {
    let target = instance.join("OpenWF").join("Hotfix.owf");
    if state.hotfix.is_empty() {
        match fs::remove_file(&target) {
            Ok(()) => {
                action(
                    receipt,
                    "hotfix",
                    "removed",
                    &target,
                    "Removed a stale launcher-managed Hotfix.owf.",
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warn(
                receipt,
                format!("Stale OpenWF/Hotfix.owf could not be removed: {error}"),
            ),
        }
        if let Err(error) = update_hotfix_record(instance, None) {
            warn(
                receipt,
                format!("Hotfix integrity record could not be cleared: {error}"),
            );
        }
        return;
    }
    if matches_digest(&target, &state.hotfix_sha256) {
        if let Err(error) = update_hotfix_record(
            instance,
            Some((
                &state.hotfix_sha256,
                fs::metadata(&target).map(|meta| meta.len()).unwrap_or(0),
            )),
        ) {
            warn(
                receipt,
                format!("Hotfix integrity record could not be updated: {error}"),
            );
        } else {
            action(
                receipt,
                "hotfix",
                "verified",
                &target,
                format!("Hotfix.owf matches active upstream {}.", state.hotfix),
            );
        }
        return;
    }
    match verified_cached_hotfix(root, state) {
        Ok(Some((cached, size))) => {
            match deploy_verified_file(&cached, &target, &state.hotfix_sha256) {
                Ok(_) => {
                    action(
                        receipt,
                        "hotfix",
                        "restored",
                        &target,
                        format!("Restored active upstream {}.", state.hotfix),
                    );
                    if let Err(error) =
                        update_hotfix_record(instance, Some((&state.hotfix_sha256, size)))
                    {
                        warn(
                            receipt,
                            format!("Restored hotfix could not be recorded: {error}"),
                        );
                    }
                }
                Err(error) => warn(
                    receipt,
                    format!("Active OpenWF/Hotfix.owf could not be restored: {error}"),
                ),
            }
        }
        Ok(None) => warn(receipt, "Active hotfix state had no cached hotfix file."),
        Err(error) => warn(
            receipt,
            format!("Cached active Hotfix.owf is unavailable or invalid: {error}"),
        ),
    }
}

fn repair_client_config(receipt: &mut QuickRepairReceipt, root: &Path, instance: &Path) {
    let openwf = instance.join("OpenWF");
    let path = openwf.join("Client Config.json");
    match fs::symlink_metadata(&openwf) {
        Ok(metadata)
            if metadata.file_type().is_dir()
                && !crate::file_ops::is_forbidden_link_reparse(&openwf, &metadata) => {}
        Ok(_) => {
            warn(
                receipt,
                "OpenWF folder is not a normal directory; Client Config.json was not read or repaired.",
            );
            return;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn(
                receipt,
                format!(
                    "OpenWF folder could not be inspected for Client Config.json repair: {error}"
                ),
            );
            return;
        }
    }
    match fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.file_type().is_file()
                && !crate::file_ops::is_forbidden_link_reparse(&path, &metadata) => {}
        Ok(_) => {
            warn(
                receipt,
                "Client Config.json is not a normal file; it was not read or repaired.",
            );
            return;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            warn(
                receipt,
                format!("Client Config.json could not be inspected before repair: {error}"),
            );
            return;
        }
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            warn(
                receipt,
                format!("Client Config.json could not be read: {error}"),
            );
            return;
        }
    };
    let valid = bytes.as_deref().is_some_and(|bytes| {
        serde_json::from_slice::<serde_json::Value>(bytes).is_ok_and(|value| value.is_object())
    });
    if valid {
        action(
            receipt,
            "client_config",
            "verified",
            &path,
            "Client Config.json is a valid JSON object and was not rewritten.",
        );
        return;
    }
    let mut backup = None;
    if bytes.as_deref().is_some() {
        let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
        let backup_path = openwf.join(format!("Client Config.json.corrupt-{stamp}"));
        match fs::rename(&path, &backup_path) {
            Ok(()) => backup = Some(backup_path),
            Err(error) => {
                warn(
                    receipt,
                    format!("Corrupt Client Config.json could not be backed up: {error}"),
                );
                return;
            }
        }
    }
    let (http, https) = match read_configured_ports(root) {
        Ok(ports) => ports,
        Err(error) => {
            warn(
                receipt,
                format!("Server ports could not be read for clean client routing: {error}"),
            );
            return;
        }
    };
    let endpoints = match openwf_core::runtime::LocalEndpoints::loopback(http, https) {
        Ok(endpoints) => endpoints,
        Err(error) => {
            warn(
                receipt,
                format!("Clean client routing ports are invalid: {error}"),
            );
            return;
        }
    };
    let profile = instance.join("profile");
    let merged = match merge_local_client_config(None, &profile, &endpoints) {
        Ok(merged) => merged,
        Err(error) => {
            warn(
                receipt,
                format!("Clean client routing could not be generated: {error}"),
            );
            return;
        }
    };
    match atomic_write(&path, &merged.bytes) {
        Ok(()) => {
            let detail = backup
                .as_ref()
                .map(|backup| {
                    format!(
                        "Backed up corrupt config to {} and regenerated clean routing.",
                        backup.display()
                    )
                })
                .unwrap_or_else(|| "Regenerated missing clean routing config.".to_owned());
            action(receipt, "client_config", "regenerated", &path, detail);
        }
        Err(error) => warn(
            receipt,
            format!("Clean Client Config.json could not be written: {error}"),
        ),
    }
}

fn check_tool_file(
    path: &Path,
    expected_sha: &str,
    label: &str,
    receipt: &mut QuickRepairReceipt,
) -> bool {
    match verify_sha256(path, expected_sha, label) {
        Ok(()) => {
            action(
                receipt,
                "runtime",
                "verified",
                path,
                format!("{label} matches its embedded pin."),
            );
            true
        }
        Err(error) => {
            warn(receipt, error);
            false
        }
    }
}

fn repair_runtime_files(receipt: &mut QuickRepairReceipt, root: &Path) {
    let layout = LauncherLayout::new(root);
    match verify_runtime(root) {
        Ok(_) => action(
            receipt,
            "runtime",
            "verified",
            &layout.runtime_manifest_file(),
            "Sealed runtime manifest verified, including node.exe and cached mongod.",
        ),
        Err(error) => warn(
            receipt,
            format!("Runtime critical-file verification failed: {error}"),
        ),
    }
    let policy = match load_toolchain_policy() {
        Ok(policy) => policy,
        Err(error) => {
            warn(
                receipt,
                format!("Embedded tool policy is unavailable: {error}"),
            );
            return;
        }
    };
    let seven_dir = layout
        .resolve_root_relative(&policy.seven_zip.extract_directory)
        .unwrap_or_default();
    check_tool_file(
        &seven_dir.join(&policy.seven_zip.executable.file_name),
        &policy.seven_zip.executable.sha256,
        "7z.exe",
        receipt,
    );
    check_tool_file(
        &seven_dir.join(&policy.seven_zip.library.file_name),
        &policy.seven_zip.library.sha256,
        "7z.dll",
        receipt,
    );
    let sideloadify = layout
        .resolve_root_relative(&policy.sideloadify.destination)
        .unwrap_or_default();
    let missing_before = is_missing(&sideloadify);
    if missing_before {
        note_quarantine(receipt, "sideloadify-cli.exe");
        let raw = layout.runtime_download_cache_dir().join(
            Path::new(&policy.sideloadify.destination)
                .file_name()
                .unwrap_or_default(),
        );
        if verify_sha256(
            &raw,
            &policy.sideloadify.sha256,
            "cached Sideloadify download",
        )
        .is_ok()
        {
            if let Err(error) = deploy_verified_file(&raw, &sideloadify, &policy.sideloadify.sha256)
            {
                note_unresolved(receipt, "sideloadify-cli.exe");
                warn(
                    receipt,
                    format!("sideloadify-cli.exe could not be restored: {error}"),
                );
            } else {
                action(
                    receipt,
                    "runtime",
                    "restored",
                    &sideloadify,
                    "Restored sideloadify-cli.exe from the verified download cache.",
                );
                note_restored(receipt, "sideloadify-cli.exe");
            }
        } else {
            note_unresolved(receipt, "sideloadify-cli.exe");
            warn(
                receipt,
                "sideloadify-cli.exe is missing and no verified download cache is available to restore it.",
            );
        }
    } else if verify_sha256(
        &sideloadify,
        &policy.sideloadify.sha256,
        "sideloadify-cli.exe",
    )
    .is_ok()
    {
        action(
            receipt,
            "runtime",
            "verified",
            &sideloadify,
            "sideloadify-cli.exe matches its embedded pin.",
        );
    } else {
        note_quarantine(receipt, "sideloadify-cli.exe");
        let raw = layout.runtime_download_cache_dir().join(
            Path::new(&policy.sideloadify.destination)
                .file_name()
                .unwrap_or_default(),
        );
        let restored = verify_sha256(
            &raw,
            &policy.sideloadify.sha256,
            "cached Sideloadify download",
        )
        .is_ok()
            && deploy_verified_file(&raw, &sideloadify, &policy.sideloadify.sha256).is_ok();
        if restored {
            action(
                receipt,
                "runtime",
                "restored",
                &sideloadify,
                "Restored modified sideloadify-cli.exe from the verified download cache.",
            );
            note_restored(receipt, "sideloadify-cli.exe");
        } else {
            note_unresolved(receipt, "sideloadify-cli.exe");
            warn(
                receipt,
                format!(
                    "sideloadify-cli.exe failed verification and could not be restored at {}.",
                    sideloadify.display()
                ),
            );
        }
    }
    if missing_before && !matches_digest(&sideloadify, &policy.sideloadify.sha256) {
        note_unresolved(receipt, "sideloadify-cli.exe");
        warn(
            receipt,
            "sideloadify-cli.exe is still unavailable after repair.",
        );
    }
    if !matches_digest(&sideloadify, &policy.sideloadify.sha256)
        && receipt
            .quarantine_files
            .iter()
            .any(|file| file == "sideloadify-cli.exe")
    {
        note_unresolved(receipt, "sideloadify-cli.exe");
    }
}

fn finish(mut receipt: QuickRepairReceipt, started: Instant) -> QuickRepairReceipt {
    receipt.quarantine_files.sort();
    receipt.restored_files.sort();
    receipt.unresolved_files.sort();
    receipt.quarantine_likely = !receipt.quarantine_files.is_empty();
    let mut messages = Vec::new();
    if !receipt.restored_files.is_empty() {
        messages.push(if receipt.ok {
            "This build is ready to play.".to_owned()
        } else if receipt.restored_files.len() == 1 {
            "The restored file is intact; review the other warnings before playing.".to_owned()
        } else {
            "The restored files are intact; review the other warnings before playing.".to_owned()
        });
    }
    for file in &receipt.restored_files {
        messages.push(format!(
            "If {file} disappears again, check Windows Security -> Protection history; only add a narrow exclusion for that specific file or subfolder if your antivirus quarantined it."
        ));
    }
    for file in &receipt.unresolved_files {
        messages.push(format!(
            "{file} could not be kept restored from the verified cache. Check Windows Security -> Protection history, resolve the quarantine or access problem, then run Quick Repair again."
        ));
    }
    if !messages.is_empty() {
        receipt.guidance = Some(messages.join("\n"));
    }
    receipt.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    receipt
}

/// Blocking implementation used by the Tauri command and unit tests.
pub(crate) fn quick_repair_in_root(
    root: &Path,
    instance_id: &str,
) -> Result<QuickRepairReceipt, SessionCommandError> {
    let policy = crate::user_install_import::policy().map_err(|error| {
        SessionCommandError::new(
            "user_import_policy_invalid",
            format!("The user-installation policy is invalid: {error}"),
            false,
        )
    })?;
    quick_repair_in_root_with_policy(root, instance_id, policy)
}

pub(crate) fn quick_repair_in_root_with_policy(
    root: &Path,
    instance_id: &str,
    user_policy: &crate::user_install_import::UserInstallPolicy,
) -> Result<QuickRepairReceipt, SessionCommandError> {
    validate_instance_id(instance_id)?;
    let layout = LauncherLayout::new(root);
    let instance = layout.game_dir(instance_id);
    let metadata = fs::symlink_metadata(&instance).map_err(|error| {
        SessionCommandError::new(
            "instance_not_found",
            format!("That installed build could not be inspected: {error}"),
            false,
        )
    })?;
    if !metadata.file_type().is_dir()
        || crate::file_ops::is_forbidden_link_reparse(&instance, &metadata)
    {
        return Err(SessionCommandError::new(
            "invalid_instance_id",
            "Quick Repair accepts only a normal direct folder under Games.",
            false,
        ));
    }
    let manifest = load_manifest(&instance).map_err(|error| {
        SessionCommandError::new(
            "installed_manifest_invalid",
            format!("Quick Repair needs a readable installed integrity record: {error}"),
            false,
        )
    })?;
    let started = Instant::now();
    let mut receipt = QuickRepairReceipt {
        instance_id: instance_id.to_owned(),
        elapsed_ms: 0,
        ok: true,
        actions: Vec::new(),
        warnings: Vec::new(),
        quarantine_likely: false,
        quarantine_files: Vec::new(),
        restored_files: Vec::new(),
        unresolved_files: Vec::new(),
        guidance: None,
    };
    repair_game_executable(&mut receipt, &instance, &manifest.executable_name);
    let special_runtime = user_policy
        .special_runtime_for(&manifest.catalog_id, &manifest.target_version)
        .map_err(|error| {
            SessionCommandError::new(
                "installed_manifest_invalid",
                format!("Quick Repair could not resolve this build's runtime: {error}"),
                false,
            )
        })?;
    if let Some(runtime) = special_runtime {
        repair_special_runtime(&mut receipt, root, &instance, runtime);
        // Special runtime builds use the 32-Bitstrapper compatibility path,
        // which does not load the 64-bit launcher's Hotfix.owf. Do not deploy
        // or report that incompatible payload for these builds.
    } else if let Some(dll_name) = manifest.bootstrapper_dll.as_deref() {
        let state = load_state(root);
        let (_, _) = repair_bootstrapper(&mut receipt, root, &instance, dll_name, state.clone());
        if let Ok(state) = &state {
            repair_hotfix(&mut receipt, root, &instance, state);
        } else if let Err(error) = &state {
            warn(
                &mut receipt,
                format!("Hotfix.owf cannot be checked without readable state: {error}"),
            );
        }
    }
    repair_client_config(&mut receipt, root, &instance);
    repair_runtime_files(&mut receipt, root);
    let tool_path = layout
        .tools_dir()
        .join("sideloadify")
        .join("sideloadify-cli.exe");
    repair_sideloadify_transform(
        &mut receipt,
        root,
        &instance,
        &manifest.executable_name,
        manifest.sideload_required,
        &tool_path,
    );
    // Remove duplicates from warnings caused by a missing file needing both
    // a quarantine note and a failed runtime check.
    let mut seen = HashSet::new();
    receipt
        .warnings
        .retain(|warning| seen.insert(warning.clone()));
    Ok(finish(receipt, started))
}

fn ensure_repair_allowed(
    jobs_active: bool,
    session_active: bool,
) -> Result<(), SessionCommandError> {
    if jobs_active {
        return Err(SessionCommandError::new(
            "repair_jobs_active",
            "Wait for the active job to finish before running Quick Repair.",
            true,
        ));
    }
    if session_active {
        return Err(SessionCommandError::new(
            "repair_session_active",
            "Stop the OpenWF session before running Quick Repair.",
            true,
        ));
    }
    Ok(())
}

#[tauri::command]
pub async fn quick_repair_instance(
    instance_id: String,
    paths: State<'_, Arc<AppPaths>>,
    jobs: State<'_, Arc<JobManager>>,
    sessions: State<'_, Arc<SessionManager>>,
) -> Result<QuickRepairReceipt, SessionCommandError> {
    let log_instance_id = instance_id.clone();
    let result: Result<QuickRepairReceipt, SessionCommandError> = async {
        ensure_configured(paths.as_ref(), "running Quick Repair")?;
        validate_instance_id(&instance_id)?;
        sessions.reap_exited_game().await;
        ensure_repair_allowed(jobs.has_active(), sessions.is_occupied().await)?;
        let Ok(_guard) = MAINTENANCE_LOCK.try_lock() else {
            return Err(SessionCommandError::new(
                "repair_busy",
                "Another component update or repair is already running.",
                true,
            ));
        };
        let root = paths.root();
        let id = instance_id;
        tokio::task::spawn_blocking(move || quick_repair_in_root(&root, &id))
            .await
            .map_err(|error| {
                SessionCommandError::new(
                    "repair_worker_failed",
                    format!("Quick Repair stopped unexpectedly: {error}"),
                    true,
                )
            })?
    }
    .await;
    if let Err(error) = &result {
        crate::launcher_log::record_command_failure(
            "quick_repair_instance",
            error,
            &[("instance_id", log_instance_id.as_str())],
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        QuickRepairReceipt, ensure_repair_allowed, finish, quick_repair_in_root,
        repair_client_config,
    };
    use crate::bootstrapper_updates::{
        cached_dll_path, cached_hotfix_path, load_state, save_state_for_test,
    };
    use crate::installed_manifest::{load_manifest, verify_installed, write_staged_manifest};
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn make_junction(link: &std::path::Path, target: &std::path::Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .unwrap();
        assert!(status.success(), "create junction fixture");
    }

    fn fixture(root: &std::path::Path) -> std::path::PathBuf {
        let instance = root.join("Games").join("demo");
        std::fs::create_dir_all(instance.join("OpenWF")).unwrap();
        std::fs::create_dir_all(instance.join(".cache/large-game-tree")).unwrap();
        std::fs::write(
            instance.join(".cache/large-game-tree/blob.bin"),
            vec![b'x'; 128 * 1024],
        )
        .unwrap();
        std::fs::write(instance.join("Warframe.x64.exe"), b"game executable").unwrap();
        let dll = b"verified bootstrapper dll";
        let hotfix = b"verified hotfix";
        std::fs::write(instance.join("dwmapi.dll"), dll).unwrap();
        std::fs::write(instance.join("OpenWF/Hotfix.owf"), hotfix).unwrap();
        write_staged_manifest(
            &instance,
            "patch:old",
            "28.9.9",
            "dwmapi.dll",
            "repair-op",
            "",
            None,
        )
        .unwrap();
        std::fs::create_dir_all(cached_dll_path(root).unwrap().parent().unwrap()).unwrap();
        std::fs::write(cached_dll_path(root).unwrap(), dll).unwrap();
        std::fs::write(cached_hotfix_path(root), hotfix).unwrap();
        let tool = root.join("Launcher/tools/sideloadify/sideloadify-cli.exe");
        std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
        std::fs::write(tool, b"not the pinned tool binary").unwrap();
        let mut state = load_state(root).unwrap();
        state.sha256 = digest(dll);
        state.hotfix = "hotfix 1".to_owned();
        state.hotfix_sha256 = digest(hotfix);
        state.version = "0.14.2".to_owned();
        save_state_for_test(root, &state).unwrap();
        instance
    }

    #[test]
    fn deleted_dll_is_restored_with_quarantine_guidance_and_cache_tree_is_ignored() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = fixture(root);
        std::fs::remove_file(instance.join("dwmapi.dll")).unwrap();
        let before_cache = std::fs::read(instance.join(".cache/large-game-tree/blob.bin")).unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        assert!(instance.join("dwmapi.dll").is_file());
        assert!(
            receipt
                .actions
                .iter()
                .any(|item| item.action == "restored" && item.path.ends_with("dwmapi.dll"))
        );
        assert!(receipt.quarantine_likely);
        assert!(
            receipt
                .quarantine_files
                .iter()
                .any(|file| file == "dwmapi.dll")
        );
        assert_eq!(receipt.restored_files, vec!["dwmapi.dll"]);
        assert!(
            !receipt
                .unresolved_files
                .iter()
                .any(|file| file == "dwmapi.dll")
        );
        let guidance = receipt.guidance.unwrap();
        assert!(
            guidance.contains("This build is ready to play.")
                || guidance.contains("The restored file is intact; review the other warnings"),
            "guidance should carry only one concise status: {guidance}"
        );
        assert!(guidance.contains(
            "If dwmapi.dll disappears again, check Windows Security -> Protection history; only add a narrow exclusion for that specific file or subfolder if your antivirus quarantined it."
        ));
        assert!(!guidance.contains("dwmapi.dll was restored from the verified cache"));
        assert!(!guidance.contains("passed its SHA-256 check"));
        assert!(!guidance.contains(&root.display().to_string()));
        let restored_advice = guidance
            .lines()
            .find(|line| line.starts_with("If dwmapi.dll disappears again"))
            .expect("restored-file advisory line");
        assert!(!restored_advice.contains("run Quick Repair again"));
        assert!(!guidance.contains("dwmapi.dll could not be kept restored"));
        assert!(!guidance.contains("exclusion for the launcher root"));
        assert!(!guidance.to_ascii_lowercase().contains("disable"));
        assert_eq!(
            std::fs::read(instance.join(".cache/large-game-tree/blob.bin")).unwrap(),
            before_cache
        );
        assert_eq!(verify_installed(&instance, false).status, "ok");
    }

    #[test]
    fn tampered_dll_is_replaced_with_quarantine_guidance() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = fixture(root);
        std::fs::write(instance.join("dwmapi.dll"), b"tampered dll").unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        assert_eq!(
            std::fs::read(instance.join("dwmapi.dll")).unwrap(),
            b"verified bootstrapper dll"
        );
        assert!(receipt.quarantine_likely);
        assert!(
            receipt
                .quarantine_files
                .iter()
                .any(|file| file == "dwmapi.dll")
        );
        assert_eq!(receipt.restored_files, vec!["dwmapi.dll"]);
        assert!(
            !receipt
                .unresolved_files
                .iter()
                .any(|file| file == "dwmapi.dll")
        );
        assert_eq!(verify_installed(&instance, false).status, "ok");
    }

    #[test]
    fn client_config_repair_refuses_junctioned_openwf_and_config_target() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let instance = root.join("Games").join("demo");
        std::fs::create_dir_all(&instance).unwrap();
        let outside = temp.path().join("outside-openwf");
        std::fs::create_dir_all(&outside).unwrap();
        let corrupt = b"{ not valid client config";
        std::fs::write(outside.join("Client Config.json"), corrupt).unwrap();
        let openwf = instance.join("OpenWF");
        make_junction(&openwf, &outside);
        let mut receipt = QuickRepairReceipt {
            instance_id: "demo".to_owned(),
            elapsed_ms: 0,
            ok: true,
            actions: Vec::new(),
            warnings: Vec::new(),
            quarantine_likely: false,
            quarantine_files: Vec::new(),
            restored_files: Vec::new(),
            unresolved_files: Vec::new(),
            guidance: None,
        };

        repair_client_config(&mut receipt, &root, &instance);

        assert!(!receipt.ok);
        assert!(
            receipt
                .warnings
                .iter()
                .any(|warning| warning.contains("OpenWF"))
        );
        assert_eq!(
            std::fs::read(outside.join("Client Config.json")).unwrap(),
            corrupt
        );
        assert!(
            std::fs::read_dir(&outside)
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().contains(".corrupt-"))
        );
        std::fs::remove_dir(&openwf).unwrap();

        std::fs::create_dir_all(&openwf).unwrap();
        let outside_target = temp.path().join("outside-target");
        std::fs::create_dir_all(&outside_target).unwrap();
        std::fs::write(outside_target.join("keep.txt"), b"outside stays").unwrap();
        let linked_config = openwf.join("Client Config.json");
        make_junction(&linked_config, &outside_target);
        let mut receipt = QuickRepairReceipt {
            instance_id: "demo".to_owned(),
            elapsed_ms: 0,
            ok: true,
            actions: Vec::new(),
            warnings: Vec::new(),
            quarantine_likely: false,
            quarantine_files: Vec::new(),
            restored_files: Vec::new(),
            unresolved_files: Vec::new(),
            guidance: None,
        };

        repair_client_config(&mut receipt, &root, &instance);

        assert!(!receipt.ok);
        assert!(
            receipt
                .warnings
                .iter()
                .any(|warning| warning.contains("Client Config.json"))
        );
        assert_eq!(
            std::fs::read(outside_target.join("keep.txt")).unwrap(),
            b"outside stays"
        );
        assert!(!outside_target.join("Client Config.json").exists());
        std::fs::remove_dir(&linked_config).unwrap();
    }

    #[test]
    fn verified_restore_guidance_advises_amber_recovery_without_rerunning_repair() {
        let started = std::time::Instant::now();
        let receipt = finish(
            QuickRepairReceipt {
                instance_id: "demo".to_owned(),
                elapsed_ms: 0,
                ok: true,
                actions: Vec::new(),
                warnings: Vec::new(),
                quarantine_likely: true,
                quarantine_files: vec!["dwmapi.dll".to_owned()],
                restored_files: vec!["dwmapi.dll".to_owned()],
                unresolved_files: Vec::new(),
                guidance: None,
            },
            started,
        );
        let guidance = receipt.guidance.expect("advisory guidance");
        assert!(guidance.contains("This build is ready to play."));
        assert!(guidance.contains("If dwmapi.dll disappears again"));
        assert!(!guidance.contains("was restored from the verified cache"));
        assert!(!guidance.contains("passed its SHA-256 check"));
        assert!(
            guidance.contains("only add a narrow exclusion for that specific file or subfolder")
        );
        assert!(!guidance.contains("run Quick Repair again"));
        assert!(!guidance.contains("Add an exclusion for"));
        assert!(!guidance.contains("likely removed"));
    }

    #[test]
    fn multiple_restored_files_share_one_advisory_status_sentence() {
        let receipt = finish(
            QuickRepairReceipt {
                instance_id: "demo".to_owned(),
                elapsed_ms: 0,
                ok: true,
                actions: Vec::new(),
                warnings: Vec::new(),
                quarantine_likely: true,
                quarantine_files: vec!["dwmapi.dll".to_owned(), "wtsapi32.dll".to_owned()],
                restored_files: vec!["dwmapi.dll".to_owned(), "wtsapi32.dll".to_owned()],
                unresolved_files: Vec::new(),
                guidance: None,
            },
            std::time::Instant::now(),
        );
        let guidance = receipt.guidance.expect("advisory guidance");
        assert_eq!(guidance.matches("This build is ready to play.").count(), 1);
        assert_eq!(
            guidance
                .matches("was restored from the verified cache")
                .count(),
            0
        );
        assert!(guidance.contains("If dwmapi.dll disappears again"));
        assert!(guidance.contains("If wtsapi32.dll disappears again"));
    }

    #[test]
    fn failed_restore_keeps_retry_guidance_and_marks_the_file_unresolved() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = fixture(root);
        std::fs::remove_file(instance.join("dwmapi.dll")).unwrap();
        std::fs::remove_file(cached_dll_path(root).unwrap()).unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        assert!(!receipt.ok);
        assert!(!instance.join("dwmapi.dll").exists());
        assert!(receipt.restored_files.is_empty());
        assert!(
            receipt
                .unresolved_files
                .iter()
                .any(|file| file == "dwmapi.dll")
        );
        let guidance = receipt.guidance.expect("failed restore guidance");
        assert!(
            guidance.contains("dwmapi.dll could not be kept restored from the verified cache.")
        );
        assert!(guidance.contains("Check Windows Security -> Protection history"));
        assert!(guidance.contains("then run Quick Repair again."));
        assert!(!guidance.contains("This build is ready to play."));
    }

    #[test]
    fn corrupt_client_config_is_backed_up_before_clean_routing_regeneration() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = fixture(root);
        let config = instance.join("OpenWF/Client Config.json");
        std::fs::write(&config, b"{not-json").unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        assert!(parsed.is_object());
        assert_eq!(parsed["server_host"], "127.0.0.1");
        let backups: Vec<_> = std::fs::read_dir(instance.join("OpenWF"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("Client Config.json.corrupt-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(backups[0].path()).unwrap(), b"{not-json");
        assert!(
            receipt
                .actions
                .iter()
                .any(|item| item.action == "regenerated")
        );

        // A valid config (including manual settings) must not be reformatted.
        let valid = br#"{"manual_note":"keep","server_host":"127.0.0.1"}"#;
        std::fs::write(&config, valid).unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        assert_eq!(std::fs::read(&config).unwrap(), valid);
        assert!(
            receipt
                .actions
                .iter()
                .any(|item| item.action == "verified" && item.component == "client_config")
        );
    }

    #[test]
    fn active_job_or_session_refuses_repair_before_any_filesystem_work() {
        assert_eq!(
            ensure_repair_allowed(true, false).unwrap_err().code,
            "repair_jobs_active"
        );
        assert_eq!(
            ensure_repair_allowed(false, true).unwrap_err().code,
            "repair_session_active"
        );
        assert!(ensure_repair_allowed(false, false).is_ok());
    }

    #[test]
    fn quick_repair_updates_managed_hotfix_and_manifest_without_touching_valid_config() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let instance = fixture(root);
        std::fs::write(instance.join("OpenWF/Hotfix.owf"), b"stale bytes").unwrap();
        let config = br#"{"manual_note":"preserve"}"#;
        std::fs::write(instance.join("OpenWF/Client Config.json"), config).unwrap();
        let receipt = quick_repair_in_root(root, "demo").unwrap();
        assert_eq!(
            std::fs::read(instance.join("OpenWF/Hotfix.owf")).unwrap(),
            b"verified hotfix"
        );
        assert_eq!(
            std::fs::read(instance.join("OpenWF/Client Config.json")).unwrap(),
            config
        );
        let manifest = load_manifest(&instance).unwrap();
        assert!(
            manifest
                .files
                .iter()
                .any(|file| file.path == "OpenWF/Hotfix.owf"
                    && file.sha256 == digest(b"verified hotfix"))
        );
        assert!(
            receipt
                .actions
                .iter()
                .any(|item| item.action == "restored" && item.component == "hotfix")
        );
        assert_eq!(verify_installed(&instance, false).status, "ok");
    }
}
