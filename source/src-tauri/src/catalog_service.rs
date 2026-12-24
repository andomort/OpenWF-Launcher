use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use openwf_core::catalog::{
    ARCHIVE_URL, CATALOG_SCHEMA_VERSION, CatalogEntry, CatalogSnapshot, CatalogStore,
    CatalogWarning, RefreshState, parse_archive,
};
use reqwest::StatusCode;
use serde::Serialize;
use tauri::State;
use tokio::sync::Mutex;

use crate::session_service::AppPaths;

const BUNDLED_SEED_JSON: &str = include_str!("../../resources/catalog/seed.json");
const ARCHIVE_RESPONSE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Stable, user-explainable command failure.
///
/// Command errors cross the Tauri boundary as structured data. The UI chooses
/// its display from the code and message rather than parsing log strings.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandError {
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub retryable: bool,
}

impl CommandError {
    fn new(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            detail: None,
            retryable,
        }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CatalogOrigin {
    Saved,
    BundledSeed,
}

/// Everything the Library screen needs to show the current catalog state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogView {
    pub entries: Vec<CatalogEntry>,
    pub warnings: Vec<CatalogWarning>,
    pub fetched_at: DateTime<Utc>,
    pub source_url: String,
    pub origin: CatalogOrigin,
    pub initial_refresh_completed: bool,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub storage_warning: Option<CommandError>,
}

/// Application service for the first catalog slice.
///
/// Network access is limited to the explicit refresh command. Loading the
/// screen only reads local files or the embedded seed, so opening the launcher
/// in later sessions does not contact the archive by itself.
pub struct CatalogService {
    paths: Arc<AppPaths>,
    client: reqwest::Client,
    refresh_lock: Mutex<()>,
}

impl CatalogService {
    pub fn new(paths: Arc<AppPaths>) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent(format!("OpenWF-Launcher/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("could not initialize the archive HTTP client: {error}"))?;

        Ok(Self {
            paths,
            client,
            refresh_lock: Mutex::new(()),
        })
    }

    fn bundled_seed(&self) -> CatalogSnapshot {
        serde_json::from_str(BUNDLED_SEED_JSON)
            .expect("the embedded seed catalog must match CatalogSnapshot and is checked by tests")
    }

    fn view_from(
        &self,
        snapshot: CatalogSnapshot,
        origin: CatalogOrigin,
        state: RefreshState,
        storage_warning: Option<CommandError>,
    ) -> CatalogView {
        CatalogView {
            entries: snapshot.entries,
            warnings: snapshot.warnings,
            fetched_at: snapshot.fetched_at,
            source_url: snapshot.source_url,
            origin,
            initial_refresh_completed: state.initial_refresh_completed,
            last_attempt_at: state.last_attempt_at,
            last_success_at: state.last_success_at,
            last_error: state.last_error,
            storage_warning,
        }
    }

    fn local_view(&self) -> CatalogView {
        if self.paths.needs_setup() {
            return self.view_from(
                self.bundled_seed(),
                CatalogOrigin::BundledSeed,
                RefreshState::default(),
                None,
            );
        }
        let store = CatalogStore::new(self.paths.root());
        let state = match store.load_state() {
            Ok(state) => state,
            Err(error) => {
                return self.view_from(
                    self.bundled_seed(),
                    CatalogOrigin::BundledSeed,
                    RefreshState::default(),
                    Some(storage_error(error)),
                );
            }
        };

        match store.load_saved_snapshot() {
            Ok(Some(snapshot)) => self.view_from(snapshot, CatalogOrigin::Saved, state, None),
            Ok(None) => {
                self.view_from(self.bundled_seed(), CatalogOrigin::BundledSeed, state, None)
            }
            Err(error) => self.view_from(
                self.bundled_seed(),
                CatalogOrigin::BundledSeed,
                state,
                Some(storage_error(error)),
            ),
        }
    }

    /// Read the same local catalog state the desktop UI uses, without network
    /// access. Diagnostic reports must not turn opening them into a refresh.
    pub(crate) fn current_view(&self) -> CatalogView {
        self.local_view()
    }

    async fn refresh(&self) -> Result<CatalogView, CommandError> {
        if self.paths.needs_setup() {
            return Err(CommandError::new(
                "catalog.setup_required",
                "Choose your OpenWF folder before refreshing the version archive.",
                false,
            ));
        }
        let store = CatalogStore::new(self.paths.root());
        // A manual click racing the first automatic refresh must not send two
        // requests. The front end also disables its button while waiting.
        let _guard = self.refresh_lock.try_lock().map_err(|_| {
            CommandError::new(
                "catalog.refresh_in_progress",
                "An archive check is already running.",
                true,
            )
        })?;

        let now = Utc::now();
        let mut state = store.load_state().map_err(storage_error)?;
        state.last_attempt_at = Some(now);
        state.last_error = None;
        // Record the attempt before network I/O. Failure to save is reported
        // below, and the initial refresh remains incomplete until true success.
        store.save_state(&state).map_err(storage_error)?;

        let attempt = self.fetch_and_store(&store, now).await;
        match attempt {
            Ok(snapshot) => {
                state.initial_refresh_completed = true;
                state.last_success_at = Some(now);
                state.last_error = None;
                store.save_state(&state).map_err(storage_error)?;
                Ok(self.view_from(snapshot, CatalogOrigin::Saved, state, None))
            }
            Err(error) => {
                state.last_error = Some(error.message.clone());
                // Preserve the previous good snapshot. A failure to persist
                // the attempted-error state must not hide the original issue.
                let _ = store.save_state(&state);
                Err(error)
            }
        }
    }

    async fn fetch_and_store(
        &self,
        store: &CatalogStore,
        fetched_at: DateTime<Utc>,
    ) -> Result<CatalogSnapshot, CommandError> {
        let mut response = self
            .client
            .get(ARCHIVE_URL)
            .header(reqwest::header::ACCEPT, "text/html")
            .send()
            .await
            .map_err(|error| {
                CommandError::new(
                    "catalog.network_unavailable",
                    "Could not reach the OpenWF version archive.",
                    true,
                )
                .with_detail(error.to_string())
            })?;

        if response.status() != StatusCode::OK {
            return Err(CommandError::new(
                "catalog.unexpected_http_status",
                format!(
                    "The OpenWF version archive returned HTTP {}.",
                    response.status().as_u16()
                ),
                true,
            ));
        }

        let bytes = crate::http_limits::read_response_bytes(
            &mut response,
            ARCHIVE_RESPONSE_LIMIT_BYTES,
        )
        .await
        .map_err(|error| match error {
            crate::http_limits::CappedBodyError::TooLarge { .. } => CommandError::new(
                "catalog.response_too_large",
                "The OpenWF version archive response was larger than expected and was not parsed.",
                false,
            ),
            other => CommandError::new(
                "catalog.download_interrupted",
                "The OpenWF version archive response ended unexpectedly.",
                true,
            )
            .with_detail(other.to_string()),
        })?;

        let html = String::from_utf8(bytes).map_err(|error| {
            CommandError::new(
                "catalog.response_not_text",
                "The OpenWF version archive returned data that was not readable text.",
                true,
            )
            .with_detail(error.to_string())
        })?;

        let parsed = parse_archive(&html).map_err(|error| {
            CommandError::new(
                "catalog.archive_schema_unrecognized",
                "The archive responded, but its version table did not match the expected layout. The previous catalog was kept.",
                true,
            )
            .with_detail(error.to_string())
        })?;

        let snapshot = CatalogSnapshot {
            schema_version: CATALOG_SCHEMA_VERSION,
            fetched_at,
            source_url: ARCHIVE_URL.to_string(),
            entries: parsed.entries,
            warnings: parsed.warnings,
        };
        store
            .save_snapshot(&snapshot, &html)
            .map_err(storage_error)?;
        Ok(snapshot)
    }
}

fn storage_error(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(
        "catalog.local_storage_error",
        "OpenWF-Launcher could not update its local catalog files.",
        true,
    )
    .with_detail(error.to_string())
}

/// Load the saved or bundled catalog without making a network request.
#[tauri::command]
pub fn load_catalog(service: State<'_, Arc<CatalogService>>) -> CatalogView {
    service.local_view()
}

/// Fetch the live archive once because the user pressed Check archive now, or
/// because the frontend saw that the first successful refresh had not happened.
#[tauri::command]
pub async fn refresh_catalog(
    service: State<'_, Arc<CatalogService>>,
) -> Result<CatalogView, CommandError> {
    service.refresh().await
}

#[cfg(test)]
mod tests {
    use super::CatalogService;
    use crate::session_service::AppPaths;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[tokio::test]
    async fn refresh_refuses_to_write_catalog_before_initial_setup() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("unconfirmed-root");
        let paths = Arc::new(AppPaths::new(root.clone(), true));
        let service = CatalogService::new(paths).unwrap();

        let error = service.refresh().await.unwrap_err();

        assert_eq!(error.code, "catalog.setup_required");
        assert!(!error.retryable);
        assert!(!root.exists(), "the suggested root must remain untouched");
        assert!(!root.join("catalog").exists());
    }
}
