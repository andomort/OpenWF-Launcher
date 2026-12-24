use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::model::{CATALOG_SCHEMA_VERSION, CatalogSnapshot, RefreshState};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Filesystem errors from the catalog store, with the affected path.
#[derive(Debug, Error)]
pub enum CatalogStoreError {
    #[error("could not access {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not read catalog JSON at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("saved catalog uses schema {found}, but this launcher supports schema {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
}

/// Owns the small metadata files under `<OpenWF root>\Launcher\state\catalog`.
///
/// This store never downloads or extracts game content. It only reads and
/// atomically replaces normalized catalog metadata, raw archive responses,
/// and refresh state.
#[derive(Debug, Clone)]
pub struct CatalogStore {
    root: PathBuf,
}

impl CatalogStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn catalog_dir(&self) -> PathBuf {
        self.root.join("Launcher").join("state").join("catalog")
    }

    pub fn current_snapshot_path(&self) -> PathBuf {
        self.catalog_dir().join("current.json")
    }

    pub fn raw_snapshot_path(&self) -> PathBuf {
        self.catalog_dir().join("raw").join("latest.html")
    }

    pub fn state_path(&self) -> PathBuf {
        self.catalog_dir().join("state.json")
    }

    /// Load the last saved live snapshot, if one exists and uses this schema.
    pub fn load_saved_snapshot(&self) -> Result<Option<CatalogSnapshot>, CatalogStoreError> {
        let path = self.current_snapshot_path();
        let Some(text) = read_text_if_exists(&path)? else {
            return Ok(None);
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SchemaHeader {
            schema_version: u32,
        }
        let header: SchemaHeader =
            serde_json::from_str(&text).map_err(|source| CatalogStoreError::Json {
                path: path.clone(),
                source,
            })?;
        if header.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogStoreError::UnsupportedSchema {
                found: header.schema_version,
                supported: CATALOG_SCHEMA_VERSION,
            });
        }
        let snapshot: CatalogSnapshot = serde_json::from_str(&text)
            .map_err(|source| CatalogStoreError::Json { path, source })?;
        Ok(Some(snapshot))
    }

    /// Load refresh state. A new or empty store has not completed its first refresh.
    pub fn load_state(&self) -> Result<RefreshState, CatalogStoreError> {
        Ok(read_json_if_exists(&self.state_path())?.unwrap_or_default())
    }

    /// Save a verified snapshot and its raw source response.
    ///
    /// Raw HTML is written first, then normalized JSON. Each file is replaced
    /// through a temporary sibling so a failed write cannot leave half a JSON
    /// document in the live path. State is saved separately so the caller can
    /// mark the initial refresh complete only after both writes succeed.
    pub fn save_snapshot(
        &self,
        snapshot: &CatalogSnapshot,
        raw_html: &str,
    ) -> Result<(), CatalogStoreError> {
        if snapshot.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogStoreError::UnsupportedSchema {
                found: snapshot.schema_version,
                supported: CATALOG_SCHEMA_VERSION,
            });
        }

        write_atomic(&self.raw_snapshot_path(), raw_html.as_bytes())?;
        write_json_atomic(&self.current_snapshot_path(), snapshot)
    }

    pub fn save_state(&self, state: &RefreshState) -> Result<(), CatalogStoreError> {
        write_json_atomic(&self.state_path(), state)
    }
}

fn read_text_if_exists(path: &Path) -> Result<Option<String>, CatalogStoreError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(CatalogStoreError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    // Tolerate a UTF-8 byte-order mark from Windows editors without hiding real JSON errors.
    Ok(Some(
        text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
    ))
}

fn read_json_if_exists<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, CatalogStoreError> {
    let Some(text) = read_text_if_exists(path)? else {
        return Ok(None);
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|source| CatalogStoreError::Json {
            path: path.to_path_buf(),
            source,
        })
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), CatalogStoreError> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|source| CatalogStoreError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CatalogStoreError> {
    let parent = path.parent().ok_or_else(|| CatalogStoreError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a file path without a parent directory cannot be written",
        ),
    })?;
    fs::create_dir_all(parent).map_err(|source| CatalogStoreError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("catalog");
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{file_name}.{}.{sequence}.{nanos}.tmp",
        std::process::id()
    ));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|source| CatalogStoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(source) = write_result {
        // This call created the unique path; the destination is untouched.
        let _ = fs::remove_file(&temporary);
        return Err(CatalogStoreError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(CatalogStoreError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::catalog::CatalogSnapshot;

    fn snapshot(fetched_at: chrono::DateTime<Utc>) -> CatalogSnapshot {
        CatalogSnapshot {
            schema_version: CATALOG_SCHEMA_VERSION,
            fetched_at,
            source_url: "https://about.openwf.io/versions".to_string(),
            entries: vec![],
            warnings: vec![],
        }
    }

    #[test]
    fn missing_files_have_safe_defaults() {
        let directory = tempfile::tempdir().expect("temporary catalog directory");
        let store = CatalogStore::new(directory.path());

        assert_eq!(store.load_saved_snapshot().expect("snapshot lookup"), None);
        assert_eq!(
            store.load_state().expect("state lookup"),
            RefreshState::default()
        );
    }

    #[test]
    fn saves_snapshot_and_replaces_it_atomically() {
        let directory = tempfile::tempdir().expect("temporary catalog directory");
        let store = CatalogStore::new(directory.path());
        let first = snapshot(Utc::now());
        let second = snapshot(Utc::now());

        store
            .save_snapshot(&first, "<html>first</html>")
            .expect("first save");
        store
            .save_snapshot(&second, "<html>second</html>")
            .expect("second save");

        assert_eq!(
            store.load_saved_snapshot().expect("load snapshot"),
            Some(second.clone())
        );
        assert_eq!(
            fs::read_to_string(store.raw_snapshot_path()).expect("raw snapshot"),
            "<html>second</html>"
        );
        assert_eq!(second.schema_version, CATALOG_SCHEMA_VERSION);
        assert!(
            directory
                .path()
                .join("Launcher")
                .join("state")
                .join("catalog")
                .join("current.json")
                .exists()
        );
    }

    #[test]
    fn newer_snapshot_schema_is_reported_before_strict_shape_deserialization() {
        let directory = tempfile::tempdir().expect("temporary catalog directory");
        let store = CatalogStore::new(directory.path());
        let path = store.current_snapshot_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            br#"{"schemaVersion":99,"completelyNewShape":{"entries":[]}}"#,
        )
        .unwrap();
        assert!(matches!(
            store.load_saved_snapshot(),
            Err(CatalogStoreError::UnsupportedSchema {
                found: 99,
                supported: CATALOG_SCHEMA_VERSION
            })
        ));
    }
}
