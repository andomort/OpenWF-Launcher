//! Integrity descriptor for the runtime and OpenWF-Core components provisioned
//! inside a launcher root.
//!
//! This verifies the selected entry files, dependency lockfile, server config,
//! and MongoDB executable before a managed session starts. It is not a signature
//! or a replacement for code signing; a party who can rewrite both the runtime
//! and this manifest controls the launcher's filesystem already.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::layout::LauncherLayout;

pub const RUNTIME_MANIFEST_SCHEMA_VERSION: u32 = 2;
pub const REQUIRED_COMPONENTS: [&str; 7] = [
    "node",
    "spaceNinjaServerEntry",
    "spaceNinjaServerLock",
    "spaceNinjaServerConfig",
    "mongoDb",
    "acquisitionWorkerEntry",
    "acquisitionWorkerMangoPackage",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeComponent {
    pub name: String,
    pub version: String,
    /// Relative to the selected `<launcher root>`, with no traversal or
    /// drive/root prefix. For example `Launcher\runtime\node\node.exe`.
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeManifest {
    pub schema_version: u32,
    pub components: Vec<RuntimeComponent>,
}

#[derive(Debug, Error)]
pub enum RuntimeManifestError {
    #[error("runtime manifest is missing or unreadable: {0}")]
    Read(String),
    #[error("runtime manifest is invalid: {0}")]
    Invalid(String),
    #[error("runtime component {component} is unreadable: {error}")]
    ComponentRead { component: String, error: String },
    #[error(
        "runtime component {component} failed SHA-256 verification (expected {expected}, got {actual})"
    )]
    DigestMismatch {
        component: String,
        expected: String,
        actual: String,
    },
}

fn hash_file(path: &Path) -> Result<String, std::io::Error> {
    crate::file_ops::sha256_file(path)
}

fn resolve_relative(
    root: &Path,
    relative: &str,
) -> Result<std::path::PathBuf, RuntimeManifestError> {
    crate::layout::resolve_relative_within(root, relative, "runtime manifest")
        .map_err(RuntimeManifestError::Invalid)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeFileStamp {
    size: u64,
    modified: SystemTime,
}

impl RuntimeFileStamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// The last runtime whose complete contents were SHA-256 verified. Only UI
/// status probes may reuse this snapshot; lifecycle actions always re-hash.
#[derive(Debug)]
struct CachedRuntimeCheck {
    runtime_root: PathBuf,
    manifest: RuntimeManifest,
    manifest_stamp: RuntimeFileStamp,
    /// Aligned with `manifest.components` in manifest order.
    component_stamps: Vec<RuntimeFileStamp>,
}

static RUNTIME_VERIFICATION_CACHE: Mutex<Option<CachedRuntimeCheck>> = Mutex::new(None);

fn metadata_snapshot(root: &Path) -> Option<CachedRuntimeCheck> {
    let manifest_path = LauncherLayout::new(root).runtime_manifest_file();
    let manifest_stamp = RuntimeFileStamp::read(&manifest_path)?;
    let bytes = fs::read(&manifest_path).ok()?;
    let manifest: RuntimeManifest = serde_json::from_slice(&bytes).ok()?;
    // Do not associate bytes read from one manifest with another manifest
    // version that replaced it while those bytes were being parsed.
    if RuntimeFileStamp::read(&manifest_path)? != manifest_stamp {
        return None;
    }
    let mut component_stamps = Vec::with_capacity(manifest.components.len());
    for component in &manifest.components {
        let path = resolve_relative(root, &component.path).ok()?;
        component_stamps.push(RuntimeFileStamp::read(&path)?);
    }
    Some(CachedRuntimeCheck {
        runtime_root: root.to_path_buf(),
        manifest,
        manifest_stamp,
        component_stamps,
    })
}

fn cached_manifest(
    cached: &Option<CachedRuntimeCheck>,
    runtime_root: &Path,
) -> Option<RuntimeManifest> {
    let cached = cached.as_ref()?;
    if cached.runtime_root != runtime_root
        || cached.manifest.components.len() != cached.component_stamps.len()
        || RuntimeFileStamp::read(&LauncherLayout::new(runtime_root).runtime_manifest_file())?
            != cached.manifest_stamp
    {
        return None;
    }
    for (component, expected) in cached
        .manifest
        .components
        .iter()
        .zip(&cached.component_stamps)
    {
        let path = resolve_relative(runtime_root, &component.path).ok()?;
        if RuntimeFileStamp::read(&path)? != *expected {
            return None;
        }
    }
    Some(cached.manifest.clone())
}

fn verify_runtime_with_cache(
    cache: &mut Option<CachedRuntimeCheck>,
    runtime_root: &Path,
) -> Result<(RuntimeManifest, bool), RuntimeManifestError> {
    if let Some(manifest) = cached_manifest(cache, runtime_root) {
        return Ok((manifest, true));
    }
    // Snapshot both sides of the full verification. The result is reusable
    // only when every compared file kept the same size and modified time.
    let before = metadata_snapshot(runtime_root);
    let manifest = match verify_runtime(runtime_root) {
        Ok(manifest) => manifest,
        Err(error) => {
            *cache = None;
            return Err(error);
        }
    };
    if let Some(before) = before
        && before.manifest == manifest
        && let Some(after) = metadata_snapshot(runtime_root)
        && after.manifest == manifest
        && after.manifest_stamp == before.manifest_stamp
        && after.component_stamps == before.component_stamps
    {
        *cache = Some(after);
    } else {
        *cache = None;
    }
    Ok((manifest, false))
}

/// Verify all required runtime and OpenWF-Core entries against their pinned
/// SHA-256 digests. `root` is the selected launcher root; component paths in
/// the schema-2 manifest are relative to it.
///
/// This always reads and hashes every component. Launch preflight, repair and
/// runtime lifecycle checks must use this function rather than the UI cache.
pub fn verify_runtime(root: &Path) -> Result<RuntimeManifest, RuntimeManifestError> {
    let manifest_path = LauncherLayout::new(root).runtime_manifest_file();
    let bytes = fs::read(&manifest_path).map_err(|error| {
        RuntimeManifestError::Read(format!("{}: {error}", manifest_path.display()))
    })?;
    let manifest: RuntimeManifest = serde_json::from_slice(&bytes)
        .map_err(|error| RuntimeManifestError::Invalid(error.to_string()))?;
    if manifest.schema_version != RUNTIME_MANIFEST_SCHEMA_VERSION {
        return Err(RuntimeManifestError::Invalid(format!(
            "unsupported schema {}",
            manifest.schema_version
        )));
    }
    for required in REQUIRED_COMPONENTS {
        if !manifest.components.iter().any(|item| item.name == required) {
            return Err(RuntimeManifestError::Invalid(format!(
                "missing required component {required}"
            )));
        }
    }
    for (index, component) in manifest.components.iter().enumerate() {
        if component.name.is_empty()
            || component.version.is_empty()
            || manifest.components[..index]
                .iter()
                .any(|prior| prior.name == component.name)
        {
            return Err(RuntimeManifestError::Invalid(
                "component names must be non-empty and unique".to_owned(),
            ));
        }
        let expected = component.sha256.trim().to_ascii_lowercase();
        if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(RuntimeManifestError::Invalid(format!(
                "component {} has an invalid SHA-256",
                component.name
            )));
        }
        let path = resolve_relative(root, &component.path)?;
        let actual = hash_file(&path).map_err(|error| RuntimeManifestError::ComponentRead {
            component: component.name.clone(),
            error: error.to_string(),
        })?;
        if actual != expected {
            return Err(RuntimeManifestError::DigestMismatch {
                component: component.name.clone(),
                expected,
                actual,
            });
        }
    }
    Ok(manifest)
}

/// Cheap status probe for the UI: reuse the last successful full verification
/// only while the manifest and every component keep identical size and mtime.
///
/// Any metadata difference or a missing file falls back to full SHA-256
/// verification and refreshes the cache. This is not a launch integrity check.
pub(crate) fn verify_runtime_cached(
    runtime_root: &Path,
) -> Result<RuntimeManifest, RuntimeManifestError> {
    let mut cache = RUNTIME_VERIFICATION_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    verify_runtime_with_cache(&mut cache, runtime_root).map(|(manifest, _)| manifest)
}

/// Drop the UI snapshot after runtime installation, replacement or a server
/// update so the next status probe performs full verification again.
pub(crate) fn invalidate_runtime_verification_cache() {
    let mut cache = RUNTIME_VERIFICATION_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *cache = None;
}

#[cfg(test)]
mod tests {
    use super::{
        RUNTIME_MANIFEST_SCHEMA_VERSION, RuntimeManifestError, verify_runtime,
        verify_runtime_with_cache,
    };
    use crate::layout::LauncherLayout;
    use sha2::{Digest, Sha256};
    use std::fs::OpenOptions;
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn layout_entries() -> [(&'static str, &'static str, &'static [u8]); 7] {
        [
            (
                "node",
                r"Launcher\runtime\node\node.exe",
                b"node".as_slice(),
            ),
            (
                "spaceNinjaServerEntry",
                r"OpenWF-Core\SpaceNinjaServer\src\index.ts",
                b"entry".as_slice(),
            ),
            (
                "spaceNinjaServerLock",
                r"OpenWF-Core\SpaceNinjaServer\package-lock.json",
                b"lock".as_slice(),
            ),
            (
                "spaceNinjaServerConfig",
                r"OpenWF-Core\SpaceNinjaServer\config.json",
                b"config".as_slice(),
            ),
            (
                "mongoDb",
                r"OpenWF-Core\SpaceNinjaServer\node_modules\.cache\mongod-x64-win32-7.0.34.exe",
                b"mongo".as_slice(),
            ),
            (
                "acquisitionWorkerEntry",
                r"Launcher\runtime\acquisition\worker\src\run-mango.js",
                b"worker".as_slice(),
            ),
            (
                "acquisitionWorkerMangoPackage",
                r"Launcher\runtime\acquisition\worker\node_modules\steam-manifest-tools\package.json",
                b"{\"version\":\"0.1.14\"}".as_slice(),
            ),
        ]
    }

    fn manifest(root: &std::path::Path, tamper_path: Option<&str>) {
        let mut components = Vec::new();
        for (name, relative, bytes) in layout_entries() {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let path_value = if tamper_path == Some(name) {
                r"..\outside"
            } else {
                relative
            };
            components.push(serde_json::json!({
                "name": name,
                "version": "test",
                "path": path_value,
                "sha256": digest(bytes),
            }));
        }
        let layout = LauncherLayout::new(root);
        std::fs::create_dir_all(layout.runtime_dir()).unwrap();
        std::fs::write(
            layout.runtime_manifest_file(),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": RUNTIME_MANIFEST_SCHEMA_VERSION,
                "components": components,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn set_modified_seconds(path: &std::path::Path, seconds: u64) {
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

    fn was_cached(cache: &mut Option<super::CachedRuntimeCheck>, root: &std::path::Path) -> bool {
        verify_runtime_with_cache(cache, root).unwrap().1
    }

    #[test]
    fn schema_v2_verifies_components_relative_to_the_launcher_root() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let verified = verify_runtime(temp.path()).expect("complete layered runtime");
        assert_eq!(verified.schema_version, 2);
        assert_eq!(verified.components.len(), 7);
        assert_eq!(
            verified.components[0].path,
            r"Launcher\runtime\node\node.exe"
        );

        // The old runtime-relative location must not be trusted as a manifest.
        let legacy = tempdir().unwrap();
        let legacy_runtime = legacy.path().join("Launcher/runtime");
        std::fs::create_dir_all(&legacy_runtime).unwrap();
        std::fs::write(
            legacy_runtime.join("manifest.json"),
            br#"{"schemaVersion":1,"components":[]}"#,
        )
        .unwrap();
        assert!(matches!(
            verify_runtime(legacy.path()),
            Err(RuntimeManifestError::Invalid(_))
        ));
    }

    #[test]
    fn verifies_rejects_tampering_and_all_forms_of_path_escape() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        verify_runtime(temp.path()).expect("complete runtime");
        let node = LauncherLayout::new(temp.path()).node_exe();
        std::fs::write(node, b"changed").unwrap();
        assert!(matches!(
            verify_runtime(temp.path()),
            Err(RuntimeManifestError::DigestMismatch { .. })
        ));

        for (name, relative) in [
            ("node", r"..\outside"),
            ("node", r"Launcher\..\Launcher\runtime\node\node.exe"),
            ("node", r"C:\Windows\System32\cmd.exe"),
            ("node", r"C:node.exe"),
            ("node", r"\Launcher\runtime\node\node.exe"),
            ("node", r"\\server\share\node.exe"),
        ] {
            let traversal = tempdir().unwrap();
            // Replace the node path marker with the specific malformed path.
            let mut components = Vec::new();
            for (entry_name, entry_relative, bytes) in layout_entries() {
                let path = traversal.path().join(entry_relative);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
                components.push(serde_json::json!({
                    "name": entry_name,
                    "version": "test",
                    "path": if entry_name == name { relative } else { entry_relative },
                    "sha256": digest(bytes),
                }));
            }
            let layout = LauncherLayout::new(traversal.path());
            std::fs::create_dir_all(layout.runtime_dir()).unwrap();
            std::fs::write(
                layout.runtime_manifest_file(),
                serde_json::to_vec(&serde_json::json!({
                    "schemaVersion": RUNTIME_MANIFEST_SCHEMA_VERSION,
                    "components": components,
                }))
                .unwrap(),
            )
            .unwrap();
            assert!(
                matches!(
                    verify_runtime(traversal.path()),
                    Err(RuntimeManifestError::Invalid(_))
                ),
                "{relative} must be rejected as a manifest component path"
            );
        }
    }

    #[test]
    fn missing_required_component_is_rejected() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let layout = LauncherLayout::new(temp.path());
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(layout.runtime_manifest_file()).unwrap())
                .unwrap();
        value["components"]
            .as_array_mut()
            .unwrap()
            .retain(|component| component["name"] != "acquisitionWorkerMangoPackage");
        std::fs::write(
            layout.runtime_manifest_file(),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            verify_runtime(temp.path()),
            Err(RuntimeManifestError::Invalid(_))
        ));
    }

    #[test]
    fn cached_runtime_check_uses_fast_path_while_files_are_unchanged() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let mut cache = None;

        let (first, first_was_cached) = verify_runtime_with_cache(&mut cache, temp.path()).unwrap();
        assert!(!first_was_cached);
        let (second, second_was_cached) =
            verify_runtime_with_cache(&mut cache, temp.path()).unwrap();

        assert!(second_was_cached);
        assert_eq!(first, second);
    }

    #[test]
    fn cached_runtime_check_rehashes_after_component_mtime_or_size_changes() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let layout = LauncherLayout::new(temp.path());
        let node = layout.node_exe();
        let mut cache = None;
        verify_runtime_with_cache(&mut cache, temp.path()).unwrap();
        assert!(was_cached(&mut cache, temp.path()));

        // A timestamp-only change misses the cache and re-hashes valid bytes.
        set_modified_seconds(&node, 1_600_000_000);
        assert!(!was_cached(&mut cache, temp.path()));
        assert!(was_cached(&mut cache, temp.path()));

        // Same byte length, different bytes and a new timestamp: only full
        // SHA-256 verification can detect this tampering.
        std::fs::write(&node, b"evil").unwrap();
        set_modified_seconds(&node, 1_600_000_060);
        assert!(matches!(
            verify_runtime_with_cache(&mut cache, temp.path()),
            Err(RuntimeManifestError::DigestMismatch { component, .. }) if component == "node"
        ));
        assert!(cache.is_none());

        // A size change also bypasses the cache and is detected immediately.
        std::fs::write(&node, b"node").unwrap();
        assert!(!was_cached(&mut cache, temp.path()));
        assert!(was_cached(&mut cache, temp.path()));
        std::fs::write(&node, b"tampered-node").unwrap();
        assert!(matches!(
            verify_runtime_with_cache(&mut cache, temp.path()),
            Err(RuntimeManifestError::DigestMismatch { component, .. }) if component == "node"
        ));
        assert!(cache.is_none());
    }

    #[test]
    fn cached_runtime_check_rehashes_after_component_deletion() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let layout = LauncherLayout::new(temp.path());
        let mongod = layout
            .server_dir()
            .join("node_modules")
            .join(".cache")
            .join("mongod-x64-win32-7.0.34.exe");
        let mut cache = None;
        verify_runtime_with_cache(&mut cache, temp.path()).unwrap();
        assert!(was_cached(&mut cache, temp.path()));

        std::fs::remove_file(&mongod).unwrap();
        assert!(matches!(
            verify_runtime_with_cache(&mut cache, temp.path()),
            Err(RuntimeManifestError::ComponentRead { component, .. }) if component == "mongoDb"
        ));
        assert!(cache.is_none());
        assert!(matches!(
            verify_runtime_with_cache(&mut cache, temp.path()),
            Err(RuntimeManifestError::ComponentRead { component, .. }) if component == "mongoDb"
        ));

        std::fs::write(&mongod, b"mongo").unwrap();
        assert!(!was_cached(&mut cache, temp.path()));
        assert!(was_cached(&mut cache, temp.path()));
    }

    #[test]
    fn cached_runtime_check_rehashes_after_manifest_metadata_changes() {
        let temp = tempdir().unwrap();
        manifest(temp.path(), None);
        let manifest_path = LauncherLayout::new(temp.path()).runtime_manifest_file();
        let mut cache = None;
        verify_runtime_with_cache(&mut cache, temp.path()).unwrap();
        assert!(was_cached(&mut cache, temp.path()));

        let bytes = std::fs::read(&manifest_path).unwrap();
        std::fs::write(&manifest_path, bytes).unwrap();
        set_modified_seconds(&manifest_path, 1_600_000_120);
        assert!(!was_cached(&mut cache, temp.path()));
        assert!(was_cached(&mut cache, temp.path()));
    }
}
