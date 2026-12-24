//! Per-manifest Steam base cache layout and completion records.
//!
//! A base directory is reusable only when a committed completion record names
//! the same depot and manifest and the game executable is present. Mango's
//! working chunk cache is separate and may be reused to finish any incomplete
//! base directory.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const BASE_COMPLETE_FILE: &str = ".openwf-base-complete.json";
pub const BASE_SCHEMA_VERSION: u32 = 1;
pub const GAME_EXECUTABLE: &str = "Warframe.x64.exe";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BaseCompletion {
    pub schema_version: u32,
    pub depot_id: String,
    pub manifest_id: String,
    pub completed_at: String,
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 24 && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn relative_base_directory(depot_id: &str, manifest_id: &str) -> Result<String, String> {
    if !valid_identifier(depot_id) || !valid_identifier(manifest_id) {
        return Err("Steam base cache identifiers must contain digits only".to_owned());
    }
    Ok(format!("bases\\{depot_id}-{manifest_id}"))
}

pub fn base_directory(
    cache_root: &Path,
    depot_id: &str,
    manifest_id: &str,
) -> Result<PathBuf, String> {
    Ok(cache_root.join(relative_base_directory(depot_id, manifest_id)?))
}

pub fn marker_path(base_directory: &Path) -> PathBuf {
    base_directory.join(BASE_COMPLETE_FILE)
}

pub fn read_completion(base_directory: &Path) -> Option<BaseCompletion> {
    let bytes = fs::read(marker_path(base_directory)).ok()?;
    let completion: BaseCompletion = serde_json::from_slice(&bytes).ok()?;
    if completion.schema_version != BASE_SCHEMA_VERSION
        || DateTime::parse_from_rfc3339(&completion.completed_at).is_err()
    {
        return None;
    }
    Some(completion)
}

/// True only for a valid completion record for this exact cache key and a
/// present `Warframe.x64.exe`. A directory with game files but no marker is
/// deliberately incomplete and must be materialized again by Mango.
pub fn is_reusable_base(base_directory: &Path, depot_id: &str, manifest_id: &str) -> bool {
    if !base_directory.join(GAME_EXECUTABLE).is_file() {
        return false;
    }
    read_completion(base_directory).is_some_and(|completion| {
        completion.depot_id == depot_id && completion.manifest_id == manifest_id
    })
}

/// Commit a completed Mango materialization. The caller must invoke this only
/// after Mango exited successfully; this function additionally refuses to
/// write the marker unless the required game executable exists.
pub fn write_completion(
    base_directory: &Path,
    depot_id: &str,
    manifest_id: &str,
) -> Result<BaseCompletion, String> {
    if !valid_identifier(depot_id) || !valid_identifier(manifest_id) {
        return Err("Steam base cache identifiers must contain digits only".to_owned());
    }
    if !base_directory.join(GAME_EXECUTABLE).is_file() {
        return Err(format!(
            "cannot mark base complete without {GAME_EXECUTABLE}"
        ));
    }
    let completion = BaseCompletion {
        schema_version: BASE_SCHEMA_VERSION,
        depot_id: depot_id.to_owned(),
        manifest_id: manifest_id.to_owned(),
        completed_at: Utc::now().to_rfc3339(),
    };
    let mut bytes = serde_json::to_vec_pretty(&completion)
        .map_err(|error| format!("serialize base completion: {error}"))?;
    bytes.push(b'\n');
    let temporary = base_directory.join(format!("{BASE_COMPLETE_FILE}.tmp"));
    let destination = marker_path(base_directory);
    let mut file =
        File::create(&temporary).map_err(|error| format!("create base completion: {error}"))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("write base completion: {error}"))?;
    drop(file);
    // A stale invalid record must never mask a genuinely finished base. Remove
    // only the generated marker immediately before replacing it atomically.
    if destination.exists() {
        fs::remove_file(&destination)
            .map_err(|error| format!("replace stale base completion: {error}"))?;
    }
    fs::rename(&temporary, &destination)
        .map_err(|error| format!("commit base completion: {error}"))?;
    Ok(completion)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_for_two_manifests() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().expect("temporary cache root");
        let first =
            base_directory(root.path(), "230411", "111111111111111111").expect("first base path");
        let second =
            base_directory(root.path(), "230411", "222222222222222222").expect("second base path");
        fs::create_dir_all(&first).expect("first base directory");
        fs::create_dir_all(&second).expect("second base directory");
        (root, first, second)
    }

    #[test]
    fn different_manifest_ids_use_separate_directories_and_never_share_reuse() {
        let (_root, first, second) = cache_for_two_manifests();
        assert_ne!(first, second);
        assert!(first.ends_with(r"bases\230411-111111111111111111"));
        assert!(second.ends_with(r"bases\230411-222222222222222222"));

        fs::write(first.join(GAME_EXECUTABLE), b"first manifest executable").unwrap();
        write_completion(&first, "230411", "111111111111111111").expect("complete first base");
        assert!(is_reusable_base(&first, "230411", "111111111111111111"));
        assert!(!is_reusable_base(&second, "230411", "222222222222222222"));
        assert!(!is_reusable_base(&second, "230411", "111111111111111111"));

        // Even a copied marker in the other cache directory names the wrong
        // manifest and therefore cannot authorize reuse.
        fs::copy(marker_path(&first), marker_path(&second)).unwrap();
        fs::write(second.join(GAME_EXECUTABLE), b"second").unwrap();
        assert!(!is_reusable_base(&second, "230411", "222222222222222222"));
        assert!(is_reusable_base(&first, "230411", "111111111111111111"));
    }

    #[test]
    fn base_folder_with_executable_but_no_completion_marker_is_not_reused() {
        let (_root, first, _second) = cache_for_two_manifests();
        fs::write(
            first.join(GAME_EXECUTABLE),
            b"partial Mango materialization",
        )
        .unwrap();
        assert!(read_completion(&first).is_none());
        let base_reused = is_reusable_base(&first, "230411", "111111111111111111");
        assert!(!base_reused);
    }

    #[test]
    fn completion_marker_requires_the_game_executable_and_matching_schema() {
        let (_root, first, _second) = cache_for_two_manifests();
        assert!(write_completion(&first, "230411", "111111111111111111").is_err());
        assert!(!marker_path(&first).exists());

        fs::write(first.join(GAME_EXECUTABLE), b"executable").unwrap();
        write_completion(&first, "230411", "111111111111111111").expect("complete base");
        assert!(is_reusable_base(&first, "230411", "111111111111111111"));
        assert!(!is_reusable_base(&first, "230411", "222222222222222222"));
        assert!(!is_reusable_base(&first, "999999", "111111111111111111"));

        let mut malformed: serde_json::Value =
            serde_json::from_slice(&fs::read(marker_path(&first)).unwrap()).unwrap();
        malformed["schemaVersion"] = serde_json::json!(99);
        fs::write(marker_path(&first), serde_json::to_vec(&malformed).unwrap()).unwrap();
        assert!(!is_reusable_base(&first, "230411", "111111111111111111"));
    }
}
