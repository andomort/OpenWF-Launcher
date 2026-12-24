use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::operations::model::{
    OPERATION_SCHEMA_VERSION, OperationJournalError, OperationRecord, validate_operation_id,
};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn hard_link_fallback(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
    ) || matches!(error.raw_os_error(), Some(1 | 5 | 50 | 1175))
}

/// Atomic JSON files under `<app root>/Launcher/state/operations`.
#[derive(Debug, Clone)]
pub struct OperationJournal {
    directory: PathBuf,
}

impl OperationJournal {
    /// Construct a journal rooted at the portable application folder.
    pub fn new(app_root: &Path) -> Self {
        Self {
            directory: app_root.join("Launcher").join("state").join("operations"),
        }
    }

    /// Directory containing one JSON file per operation.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Persist a new operation. Existing journal entries are never overwritten.
    pub fn create(&self, record: &OperationRecord) -> Result<(), OperationJournalError> {
        self.validate(record)?;
        self.ensure_directory()?;
        let path = self.path_for(&record.id)?;
        let bytes = serde_json::to_vec_pretty(record)?;
        let temporary = self.temporary_path(&record.id);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let write_result = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            // This call created the unique temporary file.
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        // Publishing with a hard link is atomic and refuses to replace an
        // existing journal entry; readers never observe a partial record.
        match fs::hard_link(&temporary, &path) {
            Ok(()) => {
                let _ = fs::remove_file(&temporary);
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&temporary);
                Err(OperationJournalError::AlreadyExists(record.id.clone()))
            }
            Err(error) if hard_link_fallback(&error) => {
                // exFAT/FAT32 and some restricted Windows environments do not
                // support hard links. Publish the already-synced temporary
                // file with an atomic same-directory rename instead.
                if path.exists() {
                    let _ = fs::remove_file(&temporary);
                    return Err(OperationJournalError::AlreadyExists(record.id.clone()));
                }
                match fs::rename(&temporary, &path) {
                    Ok(()) => Ok(()),
                    Err(rename_error) => {
                        let _ = fs::remove_file(&temporary);
                        if rename_error.kind() == io::ErrorKind::AlreadyExists {
                            Err(OperationJournalError::AlreadyExists(record.id.clone()))
                        } else {
                            Err(rename_error.into())
                        }
                    }
                }
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                Err(error.into())
            }
        }
    }

    /// Read and validate an existing operation.
    pub fn load(&self, id: &str) -> Result<OperationRecord, OperationJournalError> {
        validate_operation_id(id)?;
        let path = self.directory.join(format!("{id}.json"));
        let bytes = fs::read(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                OperationJournalError::NotFound(id.to_owned())
            } else {
                error.into()
            }
        })?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SchemaHeader {
            schema_version: u32,
        }
        let header: SchemaHeader = serde_json::from_slice(&bytes)?;
        if header.schema_version != OPERATION_SCHEMA_VERSION {
            return Err(OperationJournalError::UnsupportedSchema(
                header.schema_version,
            ));
        }
        let record: OperationRecord = serde_json::from_slice(&bytes)?;
        self.validate(&record)?;
        if record.id != id {
            return Err(OperationJournalError::InvalidId(
                crate::operations::OperationIdError::Invalid,
            ));
        }
        Ok(record)
    }

    /// Replace an existing record after its phase has changed.
    ///
    /// The caller must persist the transition before acting on the new phase.
    /// This method only writes journals; it does not execute an operation.
    pub fn save(&self, record: &OperationRecord) -> Result<(), OperationJournalError> {
        self.validate(record)?;
        self.ensure_directory()?;
        let path = self.path_for(&record.id)?;
        if !path.exists() {
            return Err(OperationJournalError::NotFound(record.id.clone()));
        }
        let bytes = serde_json::to_vec_pretty(record)?;
        let temporary = self.temporary_path(&record.id);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| -> std::io::Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        drop(file);
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        if let Err(error) = fs::rename(&temporary, &path) {
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        Ok(())
    }

    fn temporary_path(&self, id: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        self.directory.join(format!(
            ".{id}.{}.{sequence}.{nanos}.tmp",
            std::process::id()
        ))
    }

    fn ensure_directory(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.directory)
    }

    fn path_for(&self, id: &str) -> Result<PathBuf, OperationJournalError> {
        validate_operation_id(id)?;
        Ok(self.directory.join(format!("{id}.json")))
    }

    fn validate(&self, record: &OperationRecord) -> Result<(), OperationJournalError> {
        validate_operation_id(&record.id)?;
        if record.schema_version != OPERATION_SCHEMA_VERSION {
            return Err(OperationJournalError::UnsupportedSchema(
                record.schema_version,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use tempfile::tempdir;

    use super::{OperationJournal, hard_link_fallback};
    use crate::operations::{
        OperationError, OperationKind, OperationPhase, OperationRecord, validate_operation_id,
    };

    #[test]
    fn rejects_path_traversal_and_empty_ids() {
        for id in ["", "../escape", "a/b", "a\\b", "with space", "café"] {
            assert!(validate_operation_id(id).is_err(), "{id}");
        }
        assert!(validate_operation_id("install-44_1_20261221").is_ok());
    }

    #[test]
    fn hard_link_fallback_covers_portable_filesystems_and_restricted_windows_errors() {
        use std::io;

        assert!(hard_link_fallback(&io::Error::from(
            io::ErrorKind::Unsupported
        )));
        assert!(hard_link_fallback(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        for raw in [1, 5, 50, 1175] {
            assert!(
                hard_link_fallback(&io::Error::from_raw_os_error(raw)),
                "raw Windows error {raw} must use the rename fallback"
            );
        }
        assert!(!hard_link_fallback(&io::Error::from(
            io::ErrorKind::AlreadyExists
        )));
        assert!(!hard_link_fallback(&io::Error::from_raw_os_error(32)));
    }

    #[test]
    fn journal_creates_loads_and_atomically_updates_one_record() {
        let directory = tempdir().expect("temp directory");
        let journal = OperationJournal::new(directory.path());
        let now = Utc::now();
        let mut record = OperationRecord::new(
            "install-1",
            OperationKind::Install,
            Some("patch:44.1.4.1".to_owned()),
            "44.1.4.1",
            now,
        )
        .expect("valid record");
        journal.create(&record).expect("create journal");
        assert!(matches!(
            journal.create(&record),
            Err(crate::operations::OperationJournalError::AlreadyExists(_))
        ));
        assert_eq!(journal.load("install-1").expect("load"), record);

        record
            .transition(
                OperationPhase::Acquiring,
                Some("acquiring base".to_owned()),
                now,
            )
            .expect("valid transition");
        journal.save(&record).expect("save update");
        let loaded = journal.load("install-1").expect("reload");
        assert_eq!(loaded.phase, OperationPhase::Acquiring);
        assert_eq!(loaded.message.as_deref(), Some("acquiring base"));

        record
            .fail(
                OperationError {
                    code: "disk_space".to_owned(),
                    message: "Not enough free space.".to_owned(),
                    detail: None,
                },
                now,
            )
            .expect("fail active operation");
        journal.save(&record).expect("save failure");
        assert_eq!(
            journal.load("install-1").expect("reload failure").phase,
            OperationPhase::Failed
        );
    }

    #[test]
    fn phase_order_is_enforced_and_terminal_records_do_not_change() {
        let now = Utc::now();
        let mut record =
            OperationRecord::new("ordered", OperationKind::Install, None, "x", now).unwrap();
        assert!(
            record
                .transition(OperationPhase::Verifying, None, now)
                .is_err()
        );
        assert_eq!(record.phase, OperationPhase::Planned);
        for next in [
            OperationPhase::Acquiring,
            OperationPhase::Inspecting,
            OperationPhase::Staging,
            OperationPhase::Verifying,
            OperationPhase::Ready,
        ] {
            record.transition(next, None, now).expect("forward step");
        }
        assert!(record.phase.is_terminal());
        assert!(
            record
                .transition(OperationPhase::Cancelled, None, now)
                .is_err()
        );
        assert!(
            record
                .fail(
                    OperationError {
                        code: "late".to_owned(),
                        message: "too late".to_owned(),
                        detail: None,
                    },
                    now
                )
                .is_err()
        );
    }

    #[test]
    fn newer_operation_schema_is_reported_before_strict_record_deserialization() {
        let directory = tempdir().expect("temp directory");
        let journal = OperationJournal::new(directory.path());
        std::fs::create_dir_all(journal.directory()).unwrap();
        std::fs::write(
            journal.directory().join("future-op.json"),
            br#"{"schemaVersion":99,"id":"future-op","futureOnly":true}"#,
        )
        .unwrap();
        assert!(matches!(
            journal.load("future-op"),
            Err(crate::operations::OperationJournalError::UnsupportedSchema(
                99
            ))
        ));
    }

    #[test]
    fn create_and_save_leave_no_temporary_journal_files() {
        let directory = tempdir().expect("temp directory");
        let journal = OperationJournal::new(directory.path());
        let now = Utc::now();
        let mut record =
            OperationRecord::new("clean-temp", OperationKind::Install, None, "x", now).unwrap();
        journal.create(&record).unwrap();
        record
            .transition(OperationPhase::Acquiring, None, now)
            .unwrap();
        journal.save(&record).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(journal.directory())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files remained: {leftovers:?}"
        );
    }
}
